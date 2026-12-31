//! One authenticated list covers both offline and live channels. A missing row is never offline.
use super::{
    http,
    soop::{self, ID},
    PlatformError as Error,
};
use crate::{
    credential,
    error::AppError,
    proxy::{self, Purpose},
};
use omnirec_ipc::{ImportRoomInput, LiveStatus, SoopFollowingPage};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

pub(crate) const LIST: &str = "https://myapi.sooplive.com/api/favorite";
pub(crate) const GROUPS: &str = "https://myapi.sooplive.com/api/favorite/group/list";
struct Preview {
    generation: u64,
    at: Instant,
    page: SoopFollowingPage,
    resume: Option<Continuation>,
}
#[derive(Clone)]
struct Continuation {
    pages: Pages,
    next: String,
    route_revision: u64,
    started: Instant,
}
static PREVIEW: Mutex<Option<Preview>> = Mutex::new(None);
static REQUEST: AtomicU64 = AtomicU64::new(0);

#[tauri::command]
pub fn soop_cancel_follow() {
    invalidate()
}
pub fn invalidate() {
    REQUEST.fetch_add(1, Ordering::AcqRel);
    PREVIEW.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// A completed snapshot belongs to the same verified account. Cursors belong
/// to a particular session and must never be sent after renewal.
pub(crate) fn renew_preview(previous: u64, generation: u64) {
    let mut guard = PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(preview) = guard.as_mut().filter(|p| p.generation == previous) {
        preview.generation = generation;
        preview.resume = None;
    }
}

async fn request(url: &str) -> Result<Value, Error> {
    if crate::soop_auth::cookie(url).is_none() {
        return Err(soop::upstream(-606, "请先登录 SOOP"));
    }
    let req = soop::request(http::client().get(url), url, "https://www.sooplive.com");
    let r = http::execute(ID, Purpose::Follow, req, true, 0).await?;
    if matches!(r.status().as_u16(), 401 | 403) {
        return Err(soop::upstream(-606, "请复验 SOOP 登录状态"));
    }
    let body = soop::read(r).await?;
    if !body["data"].is_array()
        && ["result", "error_code", "ERROR_CODE"].iter().any(|field| {
            body[*field]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("login_required"))
        })
    {
        return Err(soop::upstream(-606, "请复验 SOOP 登录状态"));
    }
    Ok(body)
}

fn decode(v: &Value, groups: Option<&Value>) -> Result<SoopFollowingPage, Error> {
    let rows = v["data"].as_array().ok_or_else(soop::malformed)?;
    let total = soop::text(&v["total_cnt"]).parse::<u32>().ok();
    let meta = groups.and_then(|v| v["data"].as_array());
    let mut names = BTreeMap::new();
    let mut invalid_identities = 0;
    let mut start_sources = BTreeMap::new();
    let mut known = meta.is_some();
    for g in meta.into_iter().flatten() {
        let id = soop::text(&g["group_no"]);
        let name = soop::text(&g["group_name"]);
        if name.is_empty() || id.is_empty() {
            known = false
        } else {
            if names.get(&id).is_some_and(|prior| prior != &name) {
                known = false;
            }
            names.insert(id, name);
        }
    }
    let mut memberships: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut items: BTreeMap<String, LiveStatus> = BTreeMap::new();
    let mut unknown = HashSet::new();
    let mut complete = true;
    let mut saw_group_field = false;
    for group in rows {
        let nested = group
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(group));
        for r in nested {
            let id = soop::text(&r["user_id"]);
            if !soop::valid_id(&id) {
                invalid_identities += 1;
                complete = false;
                continue;
            }
            if r.get("group_no").is_some_and(|v| !v.is_null()) {
                saw_group_field = true;
            }
            let group_id = soop::text(&r["group_no"]);
            let membership = memberships.entry(id.clone()).or_default();
            let new_group =
                !group_id.is_empty() && group_id != "0" && !membership.contains(&group_id);
            if new_group {
                if !names.contains_key(&group_id) {
                    known = false;
                }
                membership.push(group_id);
            }
            let details = r["broad_info"].as_array();
            let broadcast = match (r["is_live"].as_bool(), details) {
                (Some(false), Some(a)) if a.is_empty() => Some(&Value::Null),
                (Some(false), None) if r["broad_info"].is_null() => Some(&Value::Null),
                (Some(true), Some(a)) if a.len() == 1 && a[0].is_object() => a.first(),
                _ => None,
            };
            let nick = soop::text(&r["user_nick"]);
            let info = broadcast
                .and_then(|b| soop::info(&id, &nick, b, soop::kst(&b["broad_start"])).ok());
            if info.is_none() {
                unknown.insert(id.clone());
            }
            let info = info.unwrap_or(soop::info(&id, &nick, &Value::Null, None)?);
            let status = LiveStatus {
                uid: id.clone(),
                room_id: Some(id.clone()),
                short_id: crate::db::internal_room_id_of(&info),
                uname: info.host_name,
                title: info.room_name,
                avatar_url: info.avatar_url,
                cover_url: info.cover_url,
                area_name: info.area_name,
                is_live: info.is_live,
                video_loop: false,
                started_at: info.started_at,
                online: info.online,
            };
            let source = broadcast.and_then(|b| soop::start_source(&b["broad_start"], false));
            if let Some(prev) = items.get_mut(&id) {
                if prev.short_id != status.short_id || prev.is_live != status.is_live {
                    unknown.insert(id.clone());
                }
                if !new_group {
                    complete = false;
                }
                if soop::prefer_start(
                    prev.started_at,
                    start_sources.get(&id).map(String::as_str),
                    status.started_at,
                    source,
                ) {
                    prev.started_at = status.started_at;
                    if let Some(src) = source {
                        start_sources.insert(id, src.to_owned());
                    }
                }
            } else {
                if let Some(src) = source.filter(|_| status.started_at.is_some()) {
                    start_sources.insert(id.clone(), src.to_owned());
                }
                items.insert(id, status);
            }
        }
    }
    if !names.is_empty() && !items.is_empty() && !saw_group_field {
        known = false;
    }
    if rows.is_empty() && total != Some(0) {
        return Err(soop::malformed());
    }
    for id in &unknown {
        start_sources.remove(id);
        if let Some(row) = items.get_mut(id) {
            row.is_live = false;
            row.short_id = None;
            row.started_at = None;
            row.title.clear();
            row.online = None;
        }
    }
    complete &=
        total == Some(items.len() as u32) && v["next"].is_null() && v["next_cursor"].is_null();
    Ok(SoopFollowingPage {
        invalid_identities,
        groups: names,
        start_sources,
        batch: uuid::Uuid::new_v4().to_string(),
        complete,
        resumable: false,
        groups_known: known,
        memberships,
        total: total.unwrap_or(items.len() as u32),
        items: items.into_values().collect(),
        unknown: unknown.into_iter().collect(),
    })
}
const PAGE_LIMIT: usize = 64;
const ROW_LIMIT: usize = 50_000;

// Only reconstruct paging arguments on the fixed HTTPS API. Never follow arbitrary
// URLs, propagate extra query parameters or move the session to another host.
fn next_list(page: &Value, number: usize) -> Result<Option<String>, ()> {
    use url::Url;
    let mut url = Url::parse(LIST).map_err(|_| ())?;
    let cursor = soop::text(&page["next_cursor"]);
    let next = soop::text(&page["next"]);
    let num = |k: &str| soop::text(&page[k]).parse::<usize>().ok();
    let current = num("page")
        .or_else(|| num("current_page"))
        .unwrap_or(number);
    let has_remaining = num("per_page")
        .zip(num("total_cnt"))
        .is_some_and(|(size, total)| size > 0 && current.saturating_mul(size) < total);
    if ["next", "next_cursor"]
        .iter()
        .any(|k| page[k].is_array() || page[k].is_object())
        || page["next_cursor"] == true
        || current == 0
        || current > PAGE_LIMIT
    {
        return Err(());
    }
    let (name, value) = if !cursor.is_empty() && cursor != "0" {
        ("cursor", cursor)
    } else if let Ok(n) = next.parse::<usize>() {
        if n == 0 {
            return Ok(None);
        }
        ("page", n.to_string())
    } else if !next.is_empty() && next != "true" {
        let u = url.join(&next).map_err(|_| ())?;
        if u.origin() != url.origin()
            || u.path() != url.path()
            || u.username() != ""
            || u.password().is_some()
            || u.fragment().is_some()
        {
            return Err(());
        }
        let mut params = u.query_pairs();
        let (k, v) = params.next().ok_or(())?;
        if params.next().is_some() {
            return Err(());
        }
        match k.as_ref() {
            "page" if v.parse::<usize>().is_ok_and(|n| n > 0) => ("page", v.into_owned()),
            "cursor" => ("cursor", v.into_owned()),
            _ => return Err(()),
        }
    } else if has_remaining && page["has_more"].is_null() && page["next_cursor"].is_null()
        || soop::flag(&page["has_more"])
        || soop::flag(&page["next"])
        || soop::text(&page["last_page"])
            .parse::<usize>()
            .is_ok_and(|n| n > current)
    {
        ("page", (current + 1).to_string())
    } else if ["next", "next_cursor"].iter().any(|k| {
        !matches!(&page[k], Value::Null | Value::Bool(false))
            && !matches!(soop::text(&page[k]).as_str(), "0" | "")
    }) || page["next"].is_object()
        || page["next_cursor"].is_object()
    {
        return Err(());
    } else {
        return Ok(None);
    };
    if value.is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
        return Err(());
    }
    url.query_pairs_mut().append_pair(name, &value);
    Ok(Some(url.into()))
}

#[derive(Default, Clone)]
struct Pages {
    rows: Vec<Value>,
    total: Option<u32>,
    visited: HashSet<String>,
    requests: usize,
    finished: bool,
    inconsistent: bool,
    count: usize,
}
impl Pages {
    fn append(&mut self, mut page: Value) -> Option<String> {
        let total = soop::text(&page["total_cnt"]).parse::<u32>().ok();
        if self.total.is_none() {
            self.total = total;
        }
        if total.is_some() && total != self.total {
            self.inconsistent = true;
        }
        let next = next_list(&page, self.requests);
        let rows = page.get_mut("data")?.as_array_mut()?;
        let count: usize = rows.iter().map(|x| x.as_array().map_or(1, Vec::len)).sum();
        if count + self.count > ROW_LIMIT {
            return None;
        }
        self.count += count;
        self.rows.append(rows);
        match next {
            Ok(None) => {
                self.finished = true;
                None
            }
            Ok(Some(link))
                if count > 0 && self.requests < PAGE_LIMIT && self.visited.insert(link.clone()) =>
            {
                Some(link)
            }
            _ => None,
        }
    }
    fn finish(self, meta: Option<&Value>) -> Result<SoopFollowingPage, Error> {
        if self.rows.is_empty() && !self.finished {
            return Err(soop::malformed());
        }
        let mut value = Value::Object(Default::default());
        value["data"] = Value::Array(self.rows);
        value["total_cnt"] = self.total.into();
        let mut page = decode(&value, meta)?;
        page.complete &= self.finished && !self.inconsistent;
        Ok(page)
    }
}

struct Fetched {
    generation: u64,
    page: SoopFollowingPage,
    requests: usize,
    resume: Option<Continuation>,
}
fn continuation(
    previous: &Preview,
    batch: &str,
    generation: u64,
    revision: u64,
) -> Option<Continuation> {
    let cursor = previous.resume.as_ref()?;
    (previous.generation == generation
        && previous.page.batch == batch
        && cursor.route_revision == revision
        && cursor.started.elapsed() < Duration::from_secs(900))
    .then(|| cursor.clone())
}
async fn fetch(
    preview: Option<u64>,
    batch: Option<&str>,
    round: Option<&crate::monitor::soop_budget::Round>,
) -> Result<Fetched, Error> {
    let seq = crate::account::current_login_operation(ID);
    crate::soop_auth::wait_for_session(None).await;
    let current = || {
        seq == crate::account::current_login_operation(ID)
            && preview.is_none_or(|token| token == REQUEST.load(Ordering::Acquire))
    };
    if !current() {
        return Err(soop::malformed());
    }
    let generation = credential::generation(ID);
    let mut result = fetch_once(preview, batch, round, true).await;
    if !current() {
        // Preserve a real platform rate-limit response for the monitor. A
        // concurrent account renewal must not turn it into a cancelled-page
        // parse error and lose Retry-After handling.
        if generation != credential::generation(ID)
            && matches!(&result, Err(err) if err.is_rate_limited())
        {
            return result.map_err(|err| follow_error(err, credential::is_ok(ID)));
        }
        return Err(soop::malformed());
    }
    let rejected = matches!(result, Err(Error::Upstream { code: -606, .. }));
    if rejected || (result.is_err() && generation != credential::generation(ID)) {
        let changed = crate::soop_auth::recover(generation, None).await?;
        if changed && current() {
            // Resume tokens and partial pages belong to the previous session.
            result = fetch_once(preview, None, round, false).await;
        }
    }
    result.map_err(|err| follow_error(err, credential::is_ok(ID)))
}

// The favorites endpoint can refuse a session that the identity endpoint
// has just confirmed. Only a missing or expired account needs a login prompt.
fn follow_error(err: Error, signed_in: bool) -> Error {
    match err {
        Error::Upstream { code: -606, .. } if signed_in => {
            soop::upstream(-619, "暂时无法读取 SOOP 关注列表，请稍后重试")
        }
        other => other,
    }
}

async fn fetch_once(
    preview: Option<u64>,
    batch: Option<&str>,
    round: Option<&crate::monitor::soop_budget::Round>,
    allow_recovery: bool,
) -> Result<Fetched, Error> {
    let generation = credential::generation(ID);
    let route = http::route_for(ID, Purpose::Follow, None)?;
    let current = || {
        proxy::manager().current(&route)
            && generation == credential::generation(ID)
            && preview.is_none_or(|token| token == REQUEST.load(Ordering::Acquire))
    };
    let retry = batch.and_then(|token| {
        let guard = PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
        continuation(guard.as_ref()?, token, generation, route.revision)
    });
    let (mut pages, link, started) = match retry {
        Some(cursor) => (cursor.pages, cursor.next, cursor.started),
        None => (Pages::default(), LIST.to_owned(), Instant::now()),
    };
    let mut resume = None;
    let mut next = Some(link);
    while let Some(link) = next {
        if preview.is_none() {
            crate::monitor::soop_budget::pace().await;
            if let Some(retry_after) = round.and_then(|r| r.wait_secs()) {
                return Err(Error::Throttled { retry_after });
            }
        }
        if !current() {
            return Err(soop::malformed());
        }
        pages.requests += 1;
        if let Some(round) = round {
            round.page();
        }
        match http::scoped(route.clone(), request(&link)).await {
            Ok(v) => next = pages.append(v),
            Err(e @ Error::Upstream { code: -606, .. }) => return Err(e),
            Err(e)
                if !pages.rows.is_empty()
                    && preview.is_some()
                    && (!e.prevents_alternate() || e.is_rate_limited())
                    && !e.is_proxy_blocked() =>
            {
                // Keep the failed page in memory only. A retry uses the same snapshot
                // and never hands a cursor or raw upstream response to the webview.
                pages.requests -= 1;
                resume = Some(Continuation {
                    pages: pages.clone(),
                    next: link,
                    route_revision: route.revision,
                    started,
                });
                break;
            }
            Err(e) => return Err(e),
        }
    }
    if !current() {
        return Err(soop::malformed());
    }
    let meta = if preview.is_some() {
        match http::scoped(route.clone(), request(GROUPS)).await {
            Err(e @ Error::Upstream { code: -606, .. }) if allow_recovery => {
                let changed = crate::soop_auth::recover(generation, None).await?;
                if changed || !credential::is_ok(ID) {
                    return Err(e);
                }
                None
            }
            other => other.ok(),
        }
    } else {
        None
    };
    if !current() {
        return Err(soop::malformed());
    }
    let requests = pages.requests;
    let mut page = pages.finish(meta.as_ref())?;
    page.resumable = resume.is_some();
    Ok(Fetched {
        generation,
        page,
        requests,
        resume,
    })
}
pub(crate) async fn batch(
    round: Option<&crate::monitor::soop_budget::Round>,
) -> Result<(SoopFollowingPage, usize), Error> {
    let Fetched {
        mut page, requests, ..
    } = fetch(None, None, round).await?;
    let unknown: HashSet<_> = std::mem::take(&mut page.unknown).into_iter().collect();
    page.items.retain(|s| !unknown.contains(&s.uid));
    Ok((page, requests))
}
#[tauri::command]
pub async fn soop_follow_page(batch: Option<String>) -> Result<SoopFollowingPage, AppError> {
    let request = REQUEST.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let Fetched {
        generation,
        page,
        resume,
        ..
    } = fetch(Some(request), batch.as_deref(), None).await?;
    let mut preview = PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
    if request != REQUEST.load(Ordering::Acquire) || generation != credential::generation(ID) {
        return Err(AppError::User("SOOP 关注预览已取消".into()));
    }
    *preview = Some(Preview {
        generation,
        at: Instant::now(),
        page: page.clone(),
        resume,
    });
    Ok(page)
}
/// Ignore caller-provided snapshot fields. Rebuild only selected, confirmed channel identities.
pub fn validate(
    items: &mut [ImportRoomInput],
    token: Option<&str>,
) -> Result<Vec<String>, AppError> {
    let stale = || AppError::User("SOOP 关注预览已变化，请重新读取".into());
    let guard = PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
    let current = guard
        .as_ref()
        .filter(|p| {
            p.generation == credential::generation(ID)
                && Some(p.page.batch.as_str()) == token
                && p.at.elapsed() < Duration::from_secs(900)
        })
        .ok_or_else(stale)?;
    let index: HashMap<_, _> = current
        .page
        .items
        .iter()
        .map(|s| (s.uid.as_str(), s))
        .collect();
    let mut pending = Vec::new();
    let mut selected = HashSet::new();
    for item in items {
        if item.platform.as_deref() != Some(ID) {
            continue;
        }
        if !selected.insert(item.uid.clone()) {
            return Err(stale());
        }
        let s = index
            .get(item.uid.as_str())
            .filter(|s| s.uid == item.room_id)
            .ok_or_else(stale)?;
        if current.page.unknown.contains(&s.uid) {
            pending.push(s.uid.clone())
        }
        *item = ImportRoomInput {
            platform: Some(ID.into()),
            uid: s.uid.clone(),
            room_id: s.uid.clone(),
            short_id: None,
            uname: s.uname.clone(),
            title: s.title.clone(),
            avatar_url: s.avatar_url.clone(),
            cover_url: s.cover_url.clone(),
            area_name: s.area_name.clone(),
            is_live: s.is_live,
            started_at: s.started_at,
            started_at_source: current
                .page
                .unknown
                .contains(&s.uid)
                .then(|| "pending".to_string())
                .or_else(|| current.page.start_sources.get(&s.uid).cloned()),
            online: s.online,
            video_loop: None,
            internal_room_id: s.short_id.clone(),
        };
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn soop_follow_refusal_requires_login_only_without_a_valid_session() {
        let refused = || soop::upstream(-606, "请复验 SOOP 登录状态");
        assert_eq!(follow_error(refused(), true).code(), "soop_follow_denied");
        assert_eq!(follow_error(refused(), false).code(), "soop_login");
        for signed_in in [true, false] {
            for err in [
                Error::Network(String::new()),
                soop::malformed(),
                soop::upstream(-618, ""),
            ] {
                let code = err.code();
                assert_eq!(follow_error(err, signed_in).code(), code);
            }
        }
    }

    #[test]
    fn soop_pages_merge_across_groups_and_reject_foreign_or_repeated_next() {
        let page = |id: &str, n: &str| json!({"data":[{"user_id":id,"is_live":false,"group_no":n}],"total_cnt":2});
        let groups =
            json!({"data":[{"group_no":1,"group_name":"one"},{"group_no":2,"group_name":"two"}]});
        let mut p = Pages {
            requests: 1,
            ..Default::default()
        };
        let mut first = page("001", "1");
        first["next_cursor"] = json!("a&b");
        assert_eq!(
            p.append(first.clone()).unwrap(),
            format!("{LIST}?cursor=a%26b")
        );
        let mut second = page("001", "2");
        second["next"] = json!("?page=3");
        p.requests += 1;
        assert_eq!(p.append(second).unwrap(), format!("{LIST}?page=3"));
        p.requests += 1;
        assert!(p.append(page("002", "1")).is_none());
        let result = p.finish(Some(&groups)).unwrap();
        assert!(result.complete && result.groups_known && result.items.len() == 2);
        assert_eq!(result.memberships["001"].len(), 2);
        for link in [
            "https://example.com/api/favorite?page=2",
            "?page=3&redirect=x",
            "/other?page=3",
        ] {
            assert!(next_list(&json!({"next":link}), 1).is_err());
        }
        let mut p = Pages {
            requests: 1,
            ..Default::default()
        };
        assert!(p.append(first.clone()).is_some());
        p.requests += 1;
        assert!(p.append(first).is_none());
        assert!(!p.finish(None).unwrap().complete);
        let mut p = Pages {
            requests: PAGE_LIMIT,
            ..Default::default()
        };
        assert!(p
            .append(json!({"data":[{"user_id":"a","is_live":false}],"total_cnt":1,"has_more":true}))
            .is_none());
        assert!(!p.finish(None).unwrap().complete);
    }
    #[test]
    fn soop_resume_is_bound_to_preview_identity_route_and_original_deadline() {
        let mut pages = Pages {
            requests: 1,
            ..Default::default()
        };
        let link = pages.append(json!({"data":[{"user_id":"001","is_live":false}],"total_cnt":2,"page":1,"per_page":1})).unwrap();
        assert_eq!(link, format!("{LIST}?page=2"));
        let mut preview = Preview {
            generation: 1,
            at: Instant::now(),
            page: pages.clone().finish(None).unwrap(),
            resume: Some(Continuation {
                pages,
                next: link,
                route_revision: 4,
                started: Instant::now(),
            }),
        };
        assert!(!preview.page.complete);
        let token = preview.page.batch.clone();
        for (t, g, r) in [("other", 1, 4), (&token, 2, 4), (&token, 1, 3)] {
            assert!(continuation(&preview, t, g, r).is_none());
        }
        let mut saved = continuation(&preview, &token, 1, 4).unwrap().pages;
        let mut malformed = saved.clone();
        assert!(malformed.append(json!([1, 2])).is_none());
        assert!(!malformed.finish(None).unwrap().complete);
        saved.requests += 1;
        saved.append(json!({"data":[{"user_id":"002","is_live":false}],"page":2,"total_cnt":2,"next_cursor":0}));
        let result = saved.finish(None).unwrap();
        assert!(result.complete && result.items.len() == 2);
        preview.resume.as_mut().unwrap().started -= Duration::from_secs(901);
        assert!(continuation(&preview, &token, 1, 4).is_none());

        let _serial = PREVIEW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let created = preview.at;
        *PREVIEW.lock().unwrap() = Some(preview);
        renew_preview(0, 2);
        assert!(PREVIEW.lock().unwrap().as_ref().unwrap().resume.is_some());
        renew_preview(1, 2);
        let renewed = PREVIEW.lock().unwrap().take().unwrap();
        assert_eq!(renewed.generation, 2);
        assert_eq!(renewed.page.batch, token);
        assert_eq!(renewed.at, created);
        assert!(renewed.resume.is_none());
    }
    #[test]
    fn soop_unauthorized_or_outdated_previews_cannot_commit() {
        let _serial = PREVIEW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let page = decode(
            &json!({
                "data": [{"user_id":"007","user_nick":"channel","is_live":false}],
                "total_cnt": 1
            }),
            None,
        )
        .unwrap();
        let token = page.batch.clone();
        let mut items = [ImportRoomInput {
            uid: "007".into(),
            room_id: "007".into(),
            platform: Some(ID.into()),
            short_id: None,
            uname: "forged".into(),
            title: "fake".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1),
            started_at_source: None,
            online: None,
            video_loop: None,
            internal_room_id: None,
        }];
        *PREVIEW.lock().unwrap() = Some(Preview {
            generation: credential::generation(ID),
            at: Instant::now(),
            page,
            resume: None,
        });
        assert!(validate(&mut items, Some("stale")).is_err());
        assert!(validate(&mut items, Some(&token)).is_ok());
        assert!(!items[0].is_live);
        assert_eq!(items[0].uname, "channel");
        items[0].room_id = "other".into();
        assert!(validate(&mut items, Some(&token)).is_err());
        items[0].room_id = "007".into();
        invalidate();
        assert!(validate(&mut items, Some(&token)).is_err());
    }

    static PREVIEW_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn soop_validate_preserves_non_soop_items_in_mixed_batch() {
        let _serial = PREVIEW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let page = decode(
            &json!({
                "data": [
                    {"user_id":"007","user_nick":"channel","is_live":false},
                    {"user_id":"008","user_nick":"uncertain","is_live":true,"broad_info":[]}
                ],
                "total_cnt": 2
            }),
            None,
        )
        .unwrap();
        let token = page.batch.clone();
        *PREVIEW.lock().unwrap() = Some(Preview {
            generation: credential::generation(ID),
            at: Instant::now(),
            page,
            resume: None,
        });
        let mut items = vec![
            ImportRoomInput {
                platform: Some("huya".into()),
                uid: "007".into(),
                room_id: "660000".into(),
                short_id: None,
                uname: "虎牙主播".into(),
                title: "虎牙直播".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(100),
                started_at_source: None,
                online: Some(50),
                video_loop: None,
                internal_room_id: None,
            },
            ImportRoomInput {
                platform: Some(ID.into()),
                uid: "007".into(),
                room_id: "007".into(),
                short_id: None,
                uname: "forged".into(),
                title: "fake".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(1),
                started_at_source: None,
                online: None,
                video_loop: None,
                internal_room_id: None,
            },
            ImportRoomInput {
                platform: Some(ID.into()),
                uid: "008".into(),
                room_id: "008".into(),
                short_id: None,
                uname: "forged-2".into(),
                title: "fake-2".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: None,
                started_at_source: None,
                online: None,
                video_loop: None,
                internal_room_id: None,
            },
        ];
        let pending = validate(&mut items, Some(&token)).expect("混合批次不应误拒非 SOOP 项");
        assert_eq!(pending, vec!["008".to_string()]);
        // 虎牙项（即使与 SOOP 同 uid）必须原样保留。
        assert_eq!(items[0].platform.as_deref(), Some("huya"));
        assert_eq!(items[0].room_id, "660000");
        assert_eq!(items[0].uname, "虎牙主播");
        assert!(items[0].is_live);
        // SOOP 项必须被服务端预览重建。
        assert_eq!(items[1].uname, "channel");
        assert!(!items[1].is_live);
        assert_eq!(items[2].uname, "uncertain");
        assert_eq!(items[2].started_at_source.as_deref(), Some("pending"));
        invalidate();
    }

    #[test]
    fn soop_duplicate_group_names_have_distinct_ids_and_invalid_rows_are_counted() {
        let body = json!({"total_cnt":3,"data":[
            {"user_id":"a","group_no":1,"is_live":false},
            {"user_id":"a","group_no":2,"is_live":false},
            {"user_id":"b","group_no":2,"is_live":false},
            {"user_id":"a/b","is_live":false},{}]});
        let meta =
            json!({"data":[{"group_no":1,"group_name":"same"},{"group_no":2,"group_name":"same"}]});
        let page = decode(&body, Some(&meta)).unwrap();
        assert!(page.groups_known && !page.complete);
        assert_eq!(page.groups.len(), 2);
        assert_eq!(page.invalid_identities, 2);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.memberships["a"], ["1", "2"]);
        assert_eq!(page.memberships["b"], ["2"]);
        assert!(!decode(&body, None).unwrap().groups_known);
    }
    #[test]
    fn soop_groups_do_not_duplicate_channels_or_invent_offline() {
        let mut v = json!({"total_cnt":3,"data":[
            [{"user_id":"007","group_no":1,"is_live":true,"broad_info":[{"broad_no":123,"broad_start":"2026-01-02 09:00","total_view_cnt":8}]}],
            [{"user_id":"007","group_no":2,"is_live":true,"broad_info":[{"broad_no":"123"}]}],
            {"user_id":"off","is_live":false,"last_broad_start":"2026-01-02 10:00"},
            {"user_id":"uncertain","is_live":true,"broad_info":[]}
        ]});
        let groups =
            json!({"data":[{"group_no":1,"group_name":"A"},{"group_no":2,"group_name":"B"}]});
        let p = decode(&v, Some(&groups)).unwrap();
        assert_eq!(p.items.len(), 3);
        assert!(p.complete && p.groups_known);
        assert_eq!(p.memberships["007"], ["1", "2"]);
        assert_eq!(p.start_sources["007"], "favorite_minute");
        assert_eq!(p.unknown, ["uncertain"]);
        assert!(p.items[0].is_live);
        assert_eq!(p.items[0].online, Some(8));
        assert_eq!(p.items[0].short_id.as_deref(), Some("123"));
        assert!(p.items[1].started_at.is_none());
        assert!(!decode(&v, None).unwrap().groups_known);
        v["total_cnt"] = json!(4);
        assert!(!decode(&v, Some(&groups)).unwrap().complete);
        v["total_cnt"] = json!(3);
        v["next_cursor"] = json!("next");
        assert!(!decode(&v, Some(&groups)).unwrap().complete);
    }

    #[test]
    fn soop_favorites_require_explicit_empty_and_reliable_ids() {
        assert!(decode(&json!({"data":[]}), None).is_err());
        assert!(
            decode(&json!({"total_cnt":0,"data":[]}), Some(&json!({"data":[]})))
                .unwrap()
                .complete
        );
        let invalid = decode(&json!({"total_cnt":1,"data":[{"user_id":"a/b"}]}), None).unwrap();
        assert!(!invalid.complete && invalid.items.is_empty() && invalid.invalid_identities == 1);
        let p = decode(
            &json!({"total_cnt":1,"data":[
                {"user_id":"x","is_live":false},
                {"user_id":"x","is_live":true,"broad_info":[{"broad_no":4}]}
            ]}),
            None,
        )
        .unwrap();
        assert!(!p.complete);
        assert_eq!(p.unknown, ["x"]);
    }

    #[test]
    fn soop_empty_custom_groups_distinguish_zero_group_no_from_missing_field() {
        let groups = json!({"data":[{"group_no":1,"group_name":"EmptyGroup"}]});
        let explicit_ungrouped = decode(
            &json!({"total_cnt":1,"data":[{"user_id":"007","group_no":0,"is_live":false}]}),
            Some(&groups),
        )
        .unwrap();
        assert!(explicit_ungrouped.groups_known && explicit_ungrouped.complete);
        assert!(explicit_ungrouped.memberships["007"].is_empty());

        let missing_field = decode(
            &json!({"total_cnt":1,"data":[{"user_id":"007","is_live":false}]}),
            Some(&groups),
        )
        .unwrap();
        assert!(!missing_field.groups_known);
    }
}
