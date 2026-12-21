//! 预检只读。确认值绑定片序、输入内容、弹幕、归档、保留范围和画布。
use super::{disjoint, group, policy, profile, version, Db, Pair};
use crate::{
    chat_archive::{self, Archive, Summary},
    error::AppError,
    i18n::{is_english, text},
};
use base64::Engine;
use omnirec_ipc::RecordSession;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    io::BufRead,
    path::{Path, PathBuf},
};

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    pub token: String,
    pub transcode: bool,
    pub width: u32,
    pub height: u32,
    pub removed_ms: i64,
    pub retained: usize,
    pub removed_joins: usize,
    pub retained_overlap: usize,
    pub retained_chat: usize,
    pub retained_cut: usize,
    pub duration_ms: i64,
    pub input_bytes: u64,
    pub archive_bytes: u64,
    pub legacy_clips: usize,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    Overlap,
    Chat,
    Cut,
    NoOverlap,
}

impl Kept {
    const fn code(self) -> &'static str {
        match self {
            Self::Overlap => "overlap",
            Self::Chat => "chat",
            Self::Cut => "cut",
            Self::NoOverlap => "none",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JoinState {
    None,
    Confirmed,
    NoOverlap,
    Insufficient,
}
pub(crate) struct Edit {
    pub preview: Preview,
    pub ranges: Vec<(i64, i64)>,
    pub durations: Vec<i64>,
    pub removed: Vec<i64>,
    versions: Vec<String>,
    archive_paths: Vec<(Option<PathBuf>, PathBuf)>,
    kept: Vec<(usize, Kept)>,
    pub retained_at: Vec<usize>,
}

fn changed() -> AppError {
    AppError::User(
        text(
            "录像或合并方案已变化，请重新检查并确认",
            "Recordings or merge options changed. Review the preview again.",
        )
        .into(),
    )
}
async fn identities(
    rows: &[RecordSession],
    files: &[PathBuf],
    archives: &[(Option<PathBuf>, PathBuf)],
) -> Result<Vec<String>, AppError> {
    let mut keys = Vec::new();
    for ((r, f), (raw, map)) in rows.iter().zip(files).zip(archives) {
        let track = if let Some(p) = &r.danmaku_path {
            version(p.as_ref()).await.unwrap_or_default()
        } else {
            String::new()
        };
        let raw_version = match raw {
            Some(p) => version(p).await.unwrap_or_default(),
            None => String::new(),
        };
        keys.push(format!(
            "{}:{}:{}:{}:{}:{}:{}:{}",
            r.id,
            group(r),
            r.clip_index,
            r.file_path
                .as_deref()
                .is_some_and(|p| std::path::Path::new(p) == f),
            version(f).await?,
            track,
            raw_version,
            version(map).await.unwrap_or_default(),
        ));
    }
    Ok(keys)
}

fn archive_is_legacy(summary: &Summary) -> bool {
    summary.legacy > 0 || summary.old_clips > 0
}

async fn verify_archive(archive: Archive) -> bool {
    tokio::task::spawn_blocking(move || archive.verify().is_ok())
        .await
        .unwrap_or(false)
}

fn archive_mapped(archive: &Archive) -> bool {
    let s = &archive.summary;
    archive.raw.is_some()
        && s.complete
        && s.mapped
        && !archive_is_legacy(s)
        && s.invalid == 0
        && s.errors == 0
}

pub(crate) async fn merge_safe(row: &RecordSession, ms: i64, archive: &Option<Archive>) -> bool {
    if let Some(a) = archive {
        if !a.summary.complete || a.summary.uncertain > 0 || !verify_archive(a.clone()).await {
            return false;
        }
    }
    if chat_safe(row, ms).await {
        return true;
    }
    let Some(archive) = archive else {
        return false;
    };
    archive_mapped(archive)
}

// 手动下一段只跳过回放轨上没有消息的重复前缀；归档不完整或仍有未定位消息时保留。
pub(super) async fn skip_safe(db: &Db, row: &RecordSession, ms: i64) -> bool {
    if !chat_safe(row, ms).await {
        return false;
    }
    let archive = match chat_archive::locate(db, row) {
        Ok(Some(archive)) => archive,
        Ok(None) => return true,
        Err(_) => return false,
    };
    let s = &archive.summary;
    let complete = s.complete && s.uncertain == 0 && s.invalid == 0 && s.errors == 0;
    complete && verify_archive(archive).await
}

// 已登记的轨道使用段内毫秒。需要重新映射接入时收到的弹幕却没有依据时，保留原接缝。
async fn chat_safe(row: &RecordSession, ms: i64) -> bool {
    let Some(path) = row.danmaku_path.clone() else {
        return row.danmaku_count == 0;
    };
    let expected = row.danmaku_count;
    tokio::task::spawn_blocking(move || {
        let Ok(file) = std::fs::File::open(path) else {
            return false;
        };
        let mut found = 0;
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { return false };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                return false;
            };
            found += 1;
            if value["t"].as_i64().is_none_or(|t| t < ms) {
                return false;
            }
        }
        found >= expected
    })
    .await
    .unwrap_or(false)
}

impl Edit {
    pub fn confirm(&self, token: Option<&str>) -> Result<(), AppError> {
        if token.is_some_and(|t| t != self.preview.token) {
            return Err(changed());
        }
        if self.preview.transcode && token.is_none() {
            return Err(AppError::User(
                text(
                    "这些分段需要先确认转码才能合并",
                    "Review and confirm transcoding before merging these clips.",
                )
                .into(),
            ));
        }
        Ok(())
    }
    pub async fn ensure_current(
        &self,
        rows: &[RecordSession],
        files: &[PathBuf],
    ) -> Result<(), AppError> {
        if identities(rows, files, &self.archive_paths).await? != self.versions {
            return Err(changed());
        }
        Ok(())
    }
    // 保留前段弹幕的原位置，下一段新增内容向前移 D，与物理裁的是哪一侧无关。
    #[cfg(test)]
    pub fn chat_durations(&self) -> Vec<Option<i64>> {
        self.durations
            .iter()
            .enumerate()
            .map(|(i, d)| Some(d - self.removed.get(i + 1).copied().unwrap_or(0)))
            .collect()
    }
    fn kept_joins(&self, kind: Kept) -> String {
        let mut joins: Vec<usize> = self
            .kept
            .iter()
            .filter(|(_, k)| *k == kind)
            .map(|(i, _)| *i)
            .collect();
        joins.sort_unstable();
        joins.dedup();
        joins
            .iter()
            .map(|i| format!("{}–{}", i, i + 1))
            .collect::<Vec<_>>()
            .join(", ")
    }
    pub fn message(&self) -> Option<String> {
        let mut lines = vec![];
        let en = is_english();
        if self.preview.removed_ms > 0 {
            let s = self.preview.removed_ms as f64 / 1000.;
            lines.push(if en {
                format!("Removed about {s:.2}s of repeated content. Originals kept.")
            } else {
                format!("已去除约 {s:.2} 秒重复内容，原片已保留。")
            });
        }
        for (kind, zh, english) in [
            (
                Kept::Overlap,
                "第 {joins} 段之间未确认重合，已保留完整内容，可能有重复。",
                "Kept join(s) {joins} in full: repeated content was not confirmed, so some content may repeat.",
            ),
            (
                Kept::Chat,
                "第 {joins} 段之间有弹幕无法安全跳过，已保留完整内容。",
                "Kept join(s) {joins} in full: chat messages could not be safely moved.",
            ),
            (
                Kept::Cut,
                "第 {joins} 段之间无法确认安全的画面切点，已保留完整内容。",
                "Kept join(s) {joins} in full: no safe video cut point was confirmed.",
            ),
        ] {
            let joins = self.kept_joins(kind);
            if !joins.is_empty() {
                lines.push(if en {
                    english.replace("{joins}", &joins)
                } else {
                    zh.replace("{joins}", &joins)
                });
            }
        }
        (!lines.is_empty()).then(|| lines.join(" "))
    }
}
fn unsuitable() -> AppError {
    AppError::User(text("无法安全合并这些录像，请检查媒体轨道、时长和色彩格式。原片已保留。","Cannot safely merge these recordings. Check tracks, durations and color formats. Originals kept.").into())
}

fn check_incomplete() -> AppError {
    AppError::User(
        text(
            "合并检查未完成，请稍后重试；原片已保留",
            "Merge check did not complete. Try again. Originals kept.",
        )
        .into(),
    )
}

pub(crate) async fn prepare(
    db: &Db,
    rows: &[RecordSession],
    files: &[PathBuf],
) -> Result<Edit, AppError> {
    if rows.len() != files.len() || files.len() < 2 {
        return Err(unsuitable());
    }
    let mut archives = Vec::with_capacity(rows.len());
    let mut archive_paths = Vec::with_capacity(rows.len());
    let mut archive_bytes = 0u64;
    let mut legacy_clips = 0usize;
    for row in rows {
        let archive = chat_archive::locate(db, row)?;
        let paths = archive
            .as_ref()
            .map(|a| (a.raw.clone(), a.map.clone()))
            .unwrap_or_default();
        archive_paths.push(paths);
        match &archive {
            Some(a) => {
                if a.raw.is_some() {
                    archive_bytes = archive_bytes.saturating_add(a.summary.bytes);
                }
                legacy_clips += usize::from(archive_is_legacy(&a.summary));
            }
            None if row.danmaku_count > 0
                || row
                    .danmaku_path
                    .as_deref()
                    .is_some_and(|p| Path::new(p).metadata().is_ok_and(|m| m.len() > 0)) =>
            {
                legacy_clips += 1;
            }
            None => {}
        }
        archives.push(archive);
    }
    let versions = identities(rows, files, &archive_paths).await?;
    let mut profiles = vec![];
    let mut input_bytes = 0u64;
    for f in files {
        if crate::process::shutting_down() {
            return Err(AppError::User("应用正在退出".into()));
        }
        input_bytes = input_bytes.saturating_add(f.metadata()?.len());
        let p = profile::probe(f).await.ok_or_else(unsuitable)?;
        if p.duration_ms <= 0
            || p.width == 0
            || p.height == 0
            || p.width > 16384
            || p.height > 16384
            || p.video_streams != 1
            || p.audio_streams > 1
        {
            return Err(unsuitable());
        }
        profiles.push(p);
    }
    let transcode = profiles
        .windows(2)
        .any(|w| !profile::compatible(&w[0], &w[1]));
    if transcode && profiles.iter().any(|p| p.special || p.audio.is_none()) {
        return Err(unsuitable());
    }
    let largest = profiles
        .iter()
        .max_by_key(|p| u64::from(p.width) * u64::from(p.height))
        .unwrap();
    let (width, height) = (
        largest.width.next_multiple_of(2),
        largest.height.next_multiple_of(2),
    );
    let mut durations = Vec::with_capacity(profiles.len());
    for (file, profile) in files.iter().zip(&profiles) {
        durations.push(if transcode {
            profile::transcode_duration_ms(file, profile).await
        } else {
            profile.duration_ms
        });
    }
    let mut amounts = vec![0; files.len() - 1];
    let mut states = vec![JoinState::None; files.len() - 1];
    let mut eligible = vec![false; amounts.len()];
    for (i, ab) in rows.windows(2).enumerate() {
        let (a, b) = (&ab[0], &ab[1]);
        if group(a) != group(b) || a.room_id != b.room_id || a.clip_index + 1 != b.clip_index {
            continue;
        }
        if !db
            .clip_pairs(group(a))?
            .iter()
            .any(|(l, r)| l == &a.id && r == &b.id)
        {
            eligible[i] = a
                .reason
                .as_deref()
                .is_some_and(|r| r.starts_with("quality_"))
                || a.reason.is_none();
            if eligible[i] {
                // 旧库标记互证但没有正式交界结论：按无法确认重合保留。
                states[i] = JoinState::Insufficient;
            }
            continue;
        }
        eligible[i] = true;
        let pair = Pair {
            a,
            b,
            left: &files[i],
            right: &files[i + 1],
        };
        let Some(result) = pair.check(db, true).await? else {
            if crate::process::shutting_down() {
                return Err(AppError::User("应用正在退出".into()));
            }
            return Err(check_incomplete());
        };
        states[i] = match result.reason {
            policy::OverlapReason::Confirmed => {
                amounts[i] = result.overlap_ms;
                JoinState::Confirmed
            }
            policy::OverlapReason::NoOverlap => JoinState::NoOverlap,
            policy::OverlapReason::Insufficient => JoinState::Insufficient,
        };
    }
    disjoint(&mut amounts, &durations);
    for i in 0..amounts.len() {
        if states[i] == JoinState::Confirmed && amounts[i] == 0 {
            states[i] = JoinState::Insufficient;
        }
    }
    let mut ranges: Vec<_> = durations.iter().map(|d| (0, *d)).collect();
    let mut removed = vec![0; files.len()];
    let mut retained_at = vec![];
    let mut kept = vec![];
    for (i, d) in amounts.into_iter().enumerate() {
        if !eligible[i] {
            continue;
        }
        let (cut, reason) = match states[i] {
            JoinState::None => continue,
            JoinState::NoOverlap => (None, Kept::NoOverlap),
            JoinState::Insufficient => (None, Kept::Overlap),
            JoinState::Confirmed => {
                if d == 0 {
                    (None, Kept::Overlap)
                } else if !merge_safe(&rows[i + 1], d, &archives[i + 1]).await {
                    (None, Kept::Chat)
                } else if transcode {
                    (Some((d, 0)), Kept::Cut)
                } else {
                    let cut = profile::safe_cut(
                        &files[i],
                        &files[i + 1],
                        durations[i],
                        durations[i + 1],
                        d,
                    )
                    .await;
                    (cut, Kept::Cut)
                }
            }
        };
        if let Some((tail, head)) = cut.filter(|&(l, r)| {
            l >= 0 && r >= 0 && l + r == d && durations[i] - l > ranges[i].0 && r < durations[i + 1]
        }) {
            ranges[i].1 -= tail;
            ranges[i + 1].0 = head;
            removed[i + 1] = d;
        } else {
            if reason != Kept::NoOverlap {
                retained_at.push(i + 1);
            }
            kept.push((i + 1, reason));
        }
    }
    let removed_ms = removed.iter().sum::<i64>();
    let duration_ms = durations.iter().sum::<i64>() - removed_ms;
    let kept_codes: Vec<(usize, &'static str)> =
        kept.iter().map(|(i, kind)| (*i, kind.code())).collect();
    let policy_tag = format!("{}:{}", policy::MERGE_POLICY, policy::OVERLAP_GENERATION);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(
        serde_json::to_vec(&(
            &policy_tag,
            &versions,
            &ranges,
            &removed,
            &retained_at,
            &kept_codes,
            transcode,
            width,
            height,
        ))
        .map_err(|_| changed())?,
    ));
    let preview = Preview {
        token,
        transcode,
        width,
        height,
        removed_ms,
        retained: retained_at.len(),
        removed_joins: removed.iter().filter(|&&d| d > 0).count(),
        retained_overlap: kept.iter().filter(|(_, k)| *k == Kept::Overlap).count(),
        retained_chat: kept.iter().filter(|(_, k)| *k == Kept::Chat).count(),
        retained_cut: kept.iter().filter(|(_, k)| *k == Kept::Cut).count(),
        duration_ms,
        input_bytes,
        archive_bytes,
        legacy_clips,
    };
    let edit = Edit {
        preview,
        ranges,
        durations,
        removed,
        versions,
        archive_paths,
        kept,
        retained_at,
    };
    edit.ensure_current(rows, files).await?;
    Ok(edit)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Receipt {
    pub(crate) ids: Vec<String>,
    versions: Vec<String>,
    ranges: Vec<(i64, i64)>,
    canvas: Option<(u32, u32)>,
    pub(crate) token: String,
}
impl Edit {
    fn canvas(&self) -> Option<(u32, u32)> {
        self.preview
            .transcode
            .then_some((self.preview.width, self.preview.height))
    }
    pub fn receipt(&self, rows: &[RecordSession]) -> Receipt {
        Receipt {
            ids: rows.iter().map(|r| r.id.clone()).collect(),
            versions: self.versions.clone(),
            ranges: self.ranges.clone(),
            canvas: self.canvas(),
            token: self.preview.token.clone(),
        }
    }
    fn retain_join(&mut self, i: usize) {
        let d = self.removed[i];
        self.preview.removed_ms -= d;
        self.preview.duration_ms += d;
        self.preview.retained += 1;
        self.preview.retained_cut += 1;
        self.preview.removed_joins = self.preview.removed_joins.saturating_sub(1);
        self.retained_at.push(i);
        self.retained_at.sort_unstable();
        self.kept.push((i, Kept::Cut));
        self.ranges[i - 1].1 = self.durations[i - 1];
        self.ranges[i].0 = 0;
        self.removed[i] = 0;
    }

    pub async fn render(
        &mut self,
        rows: &[RecordSession],
        inputs: &[PathBuf],
        out: &std::path::Path,
        progress: Option<&crate::postprocess::Progress<'_>>,
        cancel: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<omnirec_ipc::PostResult, AppError> {
        use crate::postprocess::{self, render_clips};
        for attempt in 0..2 {
            let p = &self.preview;
            let space = p
                .input_bytes
                .saturating_mul(if p.transcode {
                    3
                } else if p.removed_ms > 0 {
                    2
                } else {
                    1
                })
                .saturating_add(p.archive_bytes);
            if out
                .parent()
                .and_then(|d| fs4::available_space(d).ok())
                .is_some_and(|free| free < space)
            {
                return Err(AppError::User(
                    text(
                        "合并所需的临时空间不足，原片已保留",
                        "Insufficient temporary space for merging. Originals kept.",
                    )
                    .into(),
                ));
            }
            let mut result = if !p.transcode && p.removed_ms == 0 {
                let expected = postprocess::MergeDurationExpectation {
                    total_ms: p.duration_ms as u64,
                    min_clip_ms: self.durations.iter().min().map(|v| *v as u64),
                };
                postprocess::merge_into_with_cancel(
                    out.to_owned(),
                    inputs,
                    Some(expected),
                    progress,
                    cancel.clone(),
                )
                .await?
            } else {
                render_clips::render(
                    inputs,
                    &self.ranges,
                    self.canvas(),
                    out,
                    progress,
                    cancel.clone(),
                )
                .await?;
                let actual = profile::probe(out).await.ok_or_else(unsuitable)?;
                if (actual.duration_ms - p.duration_ms).abs() > 120 + 50 * inputs.len() as i64
                    || (p.transcode
                        && (actual.video != "h264"
                            || actual.audio.as_deref() != Some("aac")
                            || actual.width != p.width
                            || actual.height != p.height))
                {
                    return Err(unsuitable());
                }
                omnirec_ipc::PostResult {
                    kind: "merge".into(),
                    path: out.to_string_lossy().into_owned(),
                    size: out.metadata()?.len() as i64,
                    duration_ms: Some(actual.duration_ms as u64),
                    shortfall_ms: None,
                    warning: None,
                    overlap_message: None,
                    message: None,
                }
            };
            if let Some(i) =
                render_clips::verify(out, &self.ranges, &self.removed, cancel.clone()).await?
            {
                if attempt > 0
                    || crate::process::shutting_down()
                    || cancel.as_ref().is_some_and(|rx| *rx.borrow())
                {
                    return Err(unsuitable());
                }
                self.ensure_current(rows, inputs).await?;
                std::fs::remove_file(out)?;
                self.retain_join(i);
                continue;
            }
            result.overlap_message = self.message();
            return Ok(result);
        }
        Err(unsuitable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(retained: usize) -> Preview {
        Preview {
            token: "token".into(),
            transcode: false,
            width: 1920,
            height: 1080,
            removed_ms: 0,
            retained,
            removed_joins: 0,
            retained_overlap: 0,
            retained_chat: 0,
            retained_cut: 0,
            duration_ms: 20_000,
            input_bytes: 1,
            archive_bytes: 0,
            legacy_clips: 0,
        }
    }

    #[test]
    fn messages_distinguish_no_overlap_from_unconfirmed_and_chat_or_cut() {
        let none = Edit {
            preview: preview(0),
            ranges: vec![(0, 10_000), (0, 10_000)],
            durations: vec![10_000, 10_000],
            removed: vec![0, 0],
            versions: vec![],
            archive_paths: vec![],
            kept: vec![(1, Kept::NoOverlap)],
            retained_at: vec![],
        };
        assert_eq!(none.message(), None);
        assert_eq!(Kept::NoOverlap.code(), "none");

        let uncertain = Edit {
            preview: preview(1),
            kept: vec![(1, Kept::Overlap)],
            retained_at: vec![1],
            ..none
        };
        let message = uncertain.message().unwrap();
        assert!(message.contains("未确认重合") || message.contains("not confirmed"));
        assert!(message.contains("1–2"));

        let chat = Edit {
            preview: preview(1),
            kept: vec![(1, Kept::Chat)],
            retained_at: vec![1],
            ..uncertain
        };
        let message = chat.message().unwrap();
        assert!(message.contains("弹幕") || message.contains("chat"));
        assert_eq!(Kept::Chat.code(), "chat");
        assert_eq!(Kept::Cut.code(), "cut");
        assert_eq!(Kept::Overlap.code(), "overlap");
    }

    #[test]
    fn confirmation_requires_transcode_token_when_upgrading() {
        let mut edit = Edit {
            preview: preview(0),
            ranges: vec![(0, 10_000), (0, 10_000)],
            durations: vec![10_000, 10_000],
            removed: vec![0, 0],
            versions: vec![],
            archive_paths: vec![],
            kept: vec![],
            retained_at: vec![],
        };
        edit.preview.transcode = true;
        assert!(edit.confirm(None).is_err());
        assert!(edit.confirm(Some("old")).is_err());
        assert!(edit.confirm(Some("token")).is_ok());
    }
}
