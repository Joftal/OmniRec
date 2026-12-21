//! 301 第二批：重合缓存代次、原因代码与合并预览策略版本。
//!
//! 旧版本的 `main-main:v2` 结论（无论正值还是零值、是否有原因）都不再复用；
//! 旧行原样保留在库里作为历史记录。

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlapReason {
    /// 匹配证据充分且唯一，只有这一类允许写入正值。
    Confirmed,
    /// 取样与分析完成，本次未发现重合。
    NoOverlap,
    /// 匹配证据不足或局部无法确认；保留该交界全部内容。
    Insufficient,
}

impl OverlapReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::NoOverlap => "no_overlap",
            Self::Insufficient => "insufficient",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "confirmed" => Some(Self::Confirmed),
            "no_overlap" => Some(Self::NoOverlap),
            "insufficient" => Some(Self::Insufficient),
            _ => None,
        }
    }

    pub(crate) const fn consistent_with(self, overlap_ms: i64) -> bool {
        match self {
            Self::Confirmed => overlap_ms > 0,
            Self::NoOverlap | Self::Insufficient => overlap_ms == 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OverlapResult {
    pub overlap_ms: i64,
    pub reason: OverlapReason,
}

/// 取样与分析的新代次；旧键 `v2` 的正值和零值都不可复用。
pub(crate) const OVERLAP_GENERATION: &str = "v3";
/// 合并预览凭据策略版本；保留原因、取样或合并规则变化时一起升级。
pub(crate) const MERGE_POLICY: &str = "merge-v2";

/// 判断一条缓存版本键是否属于当前算法代次。
pub(crate) fn is_current_generation(version: &str) -> bool {
    let base = version.split('#').next().unwrap_or(version);
    base.rsplit_once(':')
        .is_some_and(|(_, generation)| generation == OVERLAP_GENERATION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_round_trip_and_only_confirmed_allows_positive_overlap() {
        for reason in [
            OverlapReason::Confirmed,
            OverlapReason::NoOverlap,
            OverlapReason::Insufficient,
        ] {
            assert_eq!(OverlapReason::parse(reason.as_str()), Some(reason));
        }
        assert_eq!(OverlapReason::parse(""), None);
        assert_eq!(OverlapReason::parse("unknown"), None);
        assert!(OverlapReason::Confirmed.consistent_with(4520));
        assert!(!OverlapReason::Confirmed.consistent_with(0));
        assert!(OverlapReason::NoOverlap.consistent_with(0));
        assert!(!OverlapReason::NoOverlap.consistent_with(4520));
        assert!(OverlapReason::Insufficient.consistent_with(0));
        assert!(!OverlapReason::Insufficient.consistent_with(1));
    }

    #[test]
    fn old_cache_generation_is_not_current() {
        assert!(is_current_generation("main-main:v3#a:b"));
        assert!(is_current_generation("source-main:v3#a:b"));
        assert!(!is_current_generation("main-main:v2#a:b"));
        assert!(!is_current_generation("main:v2"));
        assert!(!is_current_generation("main-main:v30#a:b"));
        assert!(!is_current_generation(""));
        assert_ne!(OVERLAP_GENERATION, "v2");
    }
}
