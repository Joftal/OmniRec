//! 抖音 WebSocket 签名。
//!
//! 抖音的弹幕长连接要求 `signature` 参数，算法来自官方 webmssdk（被混淆的 JS）。
//! 与其逆向一份会随时失效的实现，不如把 extract 出来的 `sign.js` 放进嵌入式引擎执行——
//! 参考项目 bililive-go 用 goja 做的也是同一件事（MIT 许可）。
//!
//! 代价：每次建连要解析 ~485KB 脚本。实测冷启动 20–40ms，只在连接/重连时发生，
//! 所以不做缓存，避免全局持有一个非 Send 的 Runtime。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, CaughtError, Coerced, Context, Runtime};

const SIGN_JS: &str = include_str!("douyin_sign.js");

/// 单次签名脚本运行的资源上限：32 MiB 堆内存、1 MiB JS 栈、3 秒墙钟预算。
/// 脚本来自内置资源，但异常输入或引擎缺陷不能拖死 Tokio 工作线程。
const SCRIPT_MEMORY_LIMIT: usize = 32 * 1024 * 1024;
const SCRIPT_STACK_LIMIT: usize = 1024 * 1024;
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_ERROR_MESSAGE_CHARS: usize = 512;
const MAX_ERROR_STACK_CHARS: usize = 2048;

/// sign.js 直接假设自己在浏览器里：它给 `document = {}` 这类未声明变量赋值。
/// 预置同名全局，既避免严格模式报错，也让它能读到 navigator.userAgent。
const PRELUDE: &str = r#"
var window = globalThis;
var document = {};
var navigator = { userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36 Edg/140.0.0.0" };
var location = {}, screen = {}, history = {}, localStorage = {}, sessionStorage = {}, crypto = {}, performance = {};
function Image() {}
function WebSocket() {}
function XMLHttpRequest() {}
function fetch() {}
function setTimeout() {}
function setInterval() {}
function clearTimeout() {}
function clearInterval() {}
"#;

fn js_err(err: rquickjs::Error) -> String {
    format!("签名脚本出错：{err}")
}

fn truncate_detail(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn compose_js_error(message: &str, stack: &str) -> String {
    let message = truncate_detail(message.trim(), MAX_ERROR_MESSAGE_CHARS);
    let stack = truncate_detail(stack.trim(), MAX_ERROR_STACK_CHARS);
    if stack.is_empty() {
        format!("签名脚本出错：{message}")
    } else {
        format!("签名脚本出错：{message}\n{stack}")
    }
}

/// 把 CatchResultExt 捕获到的 JS 异常格式化为可诊断文案（消息 + 堆栈，限制长度）。
fn format_caught_error(caught: CaughtError<'_>, timed_out: &AtomicBool) -> String {
    if timed_out.load(Ordering::Relaxed) {
        return format!(
            "签名脚本执行超时（超过 {} 秒），已中断",
            SCRIPT_TIMEOUT.as_secs()
        );
    }
    match caught {
        CaughtError::Exception(ex) => {
            let message = ex.message().unwrap_or_else(|| "未知 JS 异常".to_string());
            let stack = ex.stack().unwrap_or_default();
            compose_js_error(&message, &stack)
        }
        CaughtError::Value(value) => {
            let rendered = value
                .get::<Coerced<String>>()
                .map(|coerced| coerced.0)
                .unwrap_or_else(|_| "未知 JS 异常值".to_string());
            compose_js_error(&rendered, "")
        }
        CaughtError::Error(err) => format!("签名脚本出错：{err}"),
    }
}

fn redact_stub(text: &str, stub: &str) -> String {
    if stub.is_empty() {
        text.to_string()
    } else {
        text.replace(stub, "***")
    }
}

fn new_runtime() -> Result<(Runtime, Arc<AtomicBool>), String> {
    let runtime = Runtime::new().map_err(js_err)?;
    runtime.set_memory_limit(SCRIPT_MEMORY_LIMIT);
    runtime.set_max_stack_size(SCRIPT_STACK_LIMIT);
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&timed_out);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if Instant::now() >= deadline {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    })));
    Ok((runtime, timed_out))
}

/// 用 X-MS-STUB（参数串的 md5 十六进制）换 signature。
pub fn sign(x_ms_stub: &str) -> Result<String, String> {
    if x_ms_stub.len() != 32 || !x_ms_stub.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("X-MS-STUB 不是 32 位十六进制：{x_ms_stub}"));
    }
    let (runtime, timed_out) = new_runtime()?;
    let context = Context::full(&runtime).map_err(js_err)?;
    let result = context.with(|ctx| {
        ctx.eval::<(), _>(PRELUDE)
            .catch(&ctx)
            .map_err(|err| format_caught_error(err, timed_out.as_ref()))?;
        ctx.eval::<(), _>(SIGN_JS)
            .catch(&ctx)
            .map_err(|err| format_caught_error(err, timed_out.as_ref()))?;
        // 用 JSON 字符串字面量绑定参数，避免用户可控内容注入脚本，也避免参数
        // 直接出现在调用表达式的堆栈行里。
        let stub_literal = serde_json::to_string(x_ms_stub).map_err(|err| err.to_string())?;
        let bind = format!("var __omnirec_stub = {stub_literal};");
        ctx.eval::<(), _>(bind)
            .catch(&ctx)
            .map_err(|err| format_caught_error(err, timed_out.as_ref()))?;
        let signature: String = ctx
            .eval("get_sign(__omnirec_stub)")
            .catch(&ctx)
            .map_err(|err| format_caught_error(err, timed_out.as_ref()))?;
        if signature.is_empty() {
            return Err("get_sign 返回空值".to_string());
        }
        Ok(signature)
    });
    result.map_err(|err| redact_stub(&err, x_ms_stub))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_script(source: &str) -> Result<(), String> {
        let (runtime, timed_out) = new_runtime()?;
        let context = Context::full(&runtime).map_err(js_err)?;
        context.with(|ctx| {
            ctx.eval::<(), _>(source)
                .catch(&ctx)
                .map_err(|err| format_caught_error(err, timed_out.as_ref()))
        })
    }

    #[test]
    fn rejects_bad_stub() {
        assert!(sign("not-hex").is_err());
        assert!(sign("00112233445566778899aabbccddeeff00").is_err());
    }

    #[test]
    fn signs_a_stub() {
        let signature = sign("00112233445566778899aabbccddeeff").expect("应能算出签名");
        assert!(signature.len() >= 8, "签名太短：{signature}");
        // X-Bogus 形如 base64：字母数字加 + / =，长度 15–40。
        assert!(signature.len() >= 12, "签名太短：{signature}");
        assert!(
            signature
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')),
            "签名含异常字符：{signature}"
        );
    }

    #[test]
    fn js_exception_captures_message_and_stack() {
        let err = eval_script("function boom() { throw new Error('测试异常 boom'); } boom();")
            .expect_err("JS 抛异常必须返回错误");
        assert!(err.contains("测试异常 boom"), "缺少异常消息：{err}");
        assert!(
            err.contains("boom") || err.contains("at "),
            "缺少 JS 堆栈：{err}"
        );
        assert!(err.chars().count() <= MAX_ERROR_MESSAGE_CHARS + MAX_ERROR_STACK_CHARS + 32);
    }

    #[test]
    fn infinite_loop_is_interrupted_within_budget() {
        let started = Instant::now();
        let err = eval_script("while (true) {}").expect_err("死循环必须在预算内被中断");
        let elapsed = started.elapsed();
        assert!(
            elapsed < SCRIPT_TIMEOUT + Duration::from_secs(2),
            "中断超时预算过长：{elapsed:?}"
        );
        assert!(err.contains("超时"), "缺少超时提示：{err}");
    }

    #[test]
    fn memory_hungry_script_fails_within_limit() {
        let err = eval_script("let s = 'x'; while (true) { s = s + s; }")
            .expect_err("超过内存上限的脚本必须返回错误");
        assert!(
            !err.contains("超时"),
            "应在内存上限处失败而不是等到墙钟超时：{err}"
        );
        assert!(
            err.contains("内存")
                || err.to_ascii_lowercase().contains("memory")
                || err.contains("签名脚本出错"),
            "缺少内存/引擎错误提示：{err}"
        );
    }
}
