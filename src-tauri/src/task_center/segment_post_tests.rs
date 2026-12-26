//! 通过真实 SQLite 分页、任务聚合和命令取源验证分片后处理。时间统一以秒计，
//! 自动任务刻意同秒结束，避免依赖 FFmpeg 速度或任务返回顺序。
use super::*;
use std::sync::Arc;

struct Fixture {
    dir: tempfile::TempDir,
    db: Arc<Db>,
    closed: i64,
    finished: i64,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("history.db")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','bilibili','1','fixture',0,0)",
        )
        .unwrap();
        let boundary = now_ts() - DAY_SECS;
        Self {
            dir,
            db,
            closed: boundary - 90,
            finished: boundary + 90,
        }
    }

    fn reopen(mut self) -> Self {
        drop(self.db);
        self.db = Arc::new(Db::open(&self.dir.path().join("history.db")).unwrap());
        self
    }

    fn clip(&self, head: &str, id: &str, base: i64, local: usize, state: &str) {
        let path = self.dir.path().join(format!("{id}.flv"));
        std::fs::write(&path, id).unwrap();
        let index = base + local as i64;
        let at = self.finished;
        let path = path.to_string_lossy().replace('\'', "''");
        let end = self.closed;
        self.db.exec_batch_for_test(&format!(
            "INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at,message)
             VALUES('auto:{head}:{local}','post','{id}.flv','{state}','{head}','r',{at}-1,{at},'result {id}');
             INSERT INTO task_event(task_id,run_id,kind,stage,state,at)
             VALUES('auto:{head}:{local}','session:{head}','post','post','{state}',{at});
             INSERT INTO record_session(id,room_id,group_id,clip_index,status,started_at,ended_at,
                    source_path,file_path,file_size,post_mode,post_state)
             VALUES('{id}','r','a',{index},'finished',{end}-10,{end},'{path}','{path}',10,'custom','{state}')"
        )).unwrap();
    }

    fn snapshot(&self, limit: usize) -> TaskCenter {
        self.snapshot_with_jobs(limit, &Jobs::new())
    }

    fn snapshot_with_jobs(&self, limit: usize, jobs: &Jobs) -> TaskCenter {
        let recorder = Recorder::new(self.db.clone(), self.dir.path().to_owned(), None);
        build(
            &self.db,
            &recorder,
            jobs,
            &Default::default(),
            Some("ffmpeg"),
            limit,
        )
        .unwrap()
    }

    fn cancelled_tail() -> Self {
        let f = Self::new();
        f.clip("a", "a", 0, 0, "done");
        f.clip("a", "tail", 0, 1, "cancelled");
        f.db.bind_split_post_task("a", 1, "tail").unwrap();
        f.db.exec_batch_for_test(&format!(
            "UPDATE record_session SET file_size=length(id);
             UPDATE record_session SET ended_at=ended_at-5 WHERE id='a';
             INSERT INTO task_history(id,kind,title,state,session_id,started_at,finished_at)
             VALUES('job:finish','finalize','finish','done','a',{0}-2,{0}+1)",
            f.finished
        ))
        .unwrap();
        assert_eq!(f.db.backfill_media_files().unwrap(), 2);
        f
    }

    fn session(&self, id: &str) -> RecordSession {
        self.db.get_session(id).unwrap().unwrap()
    }

    fn retry(&self, id: &str, state: &str) {
        let at = self.finished;
        self.db.exec_batch_for_test(&format!(
            "UPDATE record_session SET post_state='{state}' WHERE id='{id}';
             INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at)
             VALUES('manual:{id}:retry:{state}','remux','{id}.flv','{state}','{id}','r',{at}-1,{at})"
        )).unwrap();
    }

    fn check_target(
        &self,
        run: &RunView,
        id: &str,
        session: &str,
        number: u32,
        count: u32,
    ) -> PostRetryTarget {
        let task = run.tasks.iter().find(|t| t.id == id).unwrap();
        assert_eq!(task.session_id.as_deref(), Some(session));
        assert_eq!((task.clip_index, task.clip_count), (Some(number), count));
        assert_eq!(task.state, "failed");
        assert_eq!(task.post_retry_eligible, Some(true));
        assert_eq!(task.finished_at, Some(self.finished));
        let expected: PostRetryTarget = serde_json::from_value(serde_json::json!({
            "taskId": id, "runId": run.id, "taskKind": task.kind,
            "clipIndex": number, "clipCount": count,
        }))
        .unwrap();
        let row = self.session(session);
        expected.verify(&self.db, &row).unwrap();
        let source = crate::commands::post_retry_source(&self.db, &row).unwrap();
        assert_eq!(source, self.dir.path().join(format!("{session}.flv")));
        assert_eq!(std::fs::read_to_string(source).unwrap(), session);
        expected
    }
}

fn stage<'a>(run: &'a RunView, key: &str) -> &'a StageView {
    run.stages.iter().find(|s| s.key == key).unwrap()
}

#[test]
fn interrupted_retry_reports_terminal_stages_and_keeps_the_exact_retry_target() {
    for (original, registered) in [
        ("cancelled", true),
        ("cancelled", false),
        ("failed", false),
        ("failed", true),
    ] {
        let f = Fixture::cancelled_tail();
        let at = f.finished + 2;
        f.db.exec_batch_for_test(&format!(
            "UPDATE record_session SET post_state='{original}' WHERE id='tail';
             UPDATE task_history SET state='{original}' WHERE session_id='tail';
             INSERT INTO task_history(id,kind,title,state,stage,session_id,room_id,started_at,detail)
             VALUES('manual:tail:retry:x','remux','tail.flv','running','converting','tail','r',{at},'convert')"
        )).unwrap();
        if !registered {
            // 无 media_file 行会在 Db::open 自动补登记。保留明确标为缺失的记录。
            f.db.exec_batch_for_test("UPDATE media_file SET state='missing' WHERE session_id='a'")
                .unwrap();
        }
        let f = f.reopen();
        assert_eq!(f.db.mark_tasks_interrupted().unwrap(), 1);
        let center = f.snapshot(10);
        let run = &center.history[0];
        assert_eq!(run.state, "interrupted");
        assert_eq!(stage(run, "post").state, "interrupted");
        assert_eq!(stage(run, "post").detail.as_deref(), Some("convert"));
        let commit = stage(run, "commit");
        assert_eq!(
            commit.state,
            if registered { "done" } else { "interrupted" }
        );
        assert_eq!(commit.detail.is_some(), registered);
        assert_eq!(center.incidents[0].action, "retry_post");
        let interrupted = run.tasks.iter().find(|t| t.state == "interrupted").unwrap();
        assert_eq!(interrupted.clip_index, Some(2));
        assert_eq!(interrupted.post_retry_eligible, Some(true));
        PostRetryTarget {
            run_id: run.id.clone(),
            task_id: interrupted.id.clone(),
            task_kind: "remux".into(),
            clip_index: Some(2),
            clip_count: 2,
        }
        .verify(&f.db, &f.session("tail"))
        .unwrap();

        // 重试中断不能遮住别的片段尚未处理的失败，即使该片的任务历史已经缺失。
        f.db.exec_batch_for_test(
            "UPDATE record_session SET post_state='failed' WHERE id='a';
             DELETE FROM task_history WHERE id='auto:a:0'",
        )
        .unwrap();
        let mixed = f.snapshot(10);
        let run = &mixed.history[0];
        assert_eq!(stage(run, "post").state, "failed");
        assert_ne!(stage(run, "commit").state, "done");
        assert!(run
            .tasks
            .iter()
            .any(|t| t.state == "failed" && t.clip_index == Some(1)));
        assert!(run
            .tasks
            .iter()
            .any(|t| t.state == "interrupted" && t.clip_index == Some(2)));
    }
}

#[test]
fn empty_clip_does_not_leave_completed_siblings_waiting_for_registration() {
    let f = Fixture::new();
    f.clip("a", "a", 0, 0, "failed");
    f.db.exec_batch_for_test(
        "UPDATE record_session SET status='failed', reason='empty', file_size=0,
         file_path=NULL, source_path=NULL, post_state='skipped' WHERE id='a'",
    )
    .unwrap();
    let single = f.snapshot(10);
    let run = &single.history[0];
    assert_eq!(stage(run, "commit").state, "skipped");
    assert_eq!(stage(run, "commit").detail, None);
    assert_eq!(stage(run, "post").state, "failed");
    f.db.exec_batch_for_test("DELETE FROM task_history WHERE id='auto:a:0'")
        .unwrap();
    let no_post = f.snapshot(10);
    assert_eq!(stage(&no_post.history[0], "post").state, "skipped");
    assert_eq!(stage(&no_post.history[0], "commit").state, "skipped");

    f.clip("a", "tail", 0, 1, "failed");
    f.db.bind_split_post_task("a", 1, "tail").unwrap();
    // Fixture::clip 写入文件的内容就是 id，登记大小须与真实文件一致。
    f.db.exec_batch_for_test("UPDATE record_session SET file_size=length(id) WHERE id='tail'")
        .unwrap();
    let f = f.reopen();
    assert_eq!(stage(&f.snapshot(10).history[0], "commit").state, "pending");
    f.retry("tail", "done");
    let recovered = f.snapshot(10);
    assert_eq!(stage(&recovered.history[0], "commit").state, "partial");
    f.db.exec_batch_for_test("UPDATE media_file SET state='missing' WHERE session_id='tail'")
        .unwrap();
    let missing = f.snapshot(10);
    let commit = stage(&missing.history[0], "commit");
    assert!(!matches!(commit.state.as_str(), "done" | "partial"));
    assert_eq!(commit.detail, None);
}

#[test]
fn cancelled_post_keeps_registered_main_file_and_media_retry_after_restart() {
    let f = Fixture::cancelled_tail().reopen();
    let center = f.snapshot(10);
    let run = &center.history[0];
    assert_eq!(run.state, "cancelled");
    assert_eq!(stage(run, "post").state, "cancelled");
    assert_eq!(stage(run, "finalize").state, "done");
    assert_eq!(stage(run, "commit").state, "done");
    assert_eq!(stage(run, "commit").detail, f.session("tail").file_path);
    assert_eq!(center.summary.failed, 0);
    assert!(center.incidents.is_empty());
    assert_eq!(
        crate::commands::post_retry_source(&f.db, &f.session("tail")).unwrap(),
        f.dir.path().join("tail.flv")
    );

    let jobs = Jobs::new();
    for (kind, id, session) in [
        ("finalize", "job:now", "a"),
        ("post", "manual:tail:retry", "tail"),
    ] {
        jobs.start_external(
            id,
            kind,
            "retry",
            None,
            Some(session.into()),
            Some("r".into()),
        );
        let active = f.snapshot_with_jobs(10, &jobs);
        assert_eq!(active.running.len(), 1);
        assert_ne!(stage(&active.running[0], "commit").state, "done");
        jobs.finish_external(id, "done", None);
    }
    f.retry("tail", "failed");
    let failed = f.snapshot(10);
    assert_eq!(failed.summary.failed, 1);
    let run = &failed.history[0];
    assert_eq!(run.state, "partial");
    assert_eq!(stage(run, "commit").state, "pending");
    f.check_target(run, "manual:tail:retry:failed", "tail", 2, 2);
    f.retry("tail", "done");
    let done = f.snapshot(10);
    assert_eq!(done.summary.failed, 0);
    assert_eq!(done.history[0].state, "done");
    assert_eq!(stage(&done.history[0], "commit").state, "done");
}

#[test]
fn cancelled_post_requires_matching_registration_for_every_clip_and_no_pending_work() {
    let f = Fixture::cancelled_tail();
    for update in [
        "DELETE FROM media_file WHERE session_id='a'",
        "UPDATE media_file SET role='source' WHERE session_id='tail'",
        "UPDATE media_file SET state='missing' WHERE session_id='tail'",
        "UPDATE media_file SET deleted_at=1 WHERE session_id='a'",
        "UPDATE media_file SET size=size+1 WHERE session_id='tail'",
        "UPDATE media_file SET path=path||'.other' WHERE session_id='a'",
        "UPDATE media_file SET size=0; UPDATE record_session SET file_size=0 WHERE id='a'",
        "UPDATE record_session SET ended_at=NULL WHERE id='a'",
        "UPDATE record_session SET post_state='posting' WHERE id='a'",
        "UPDATE task_history SET state='failed' WHERE kind='finalize'",
        "INSERT INTO source_pending(id,group_id,next_id) VALUES ('a','a','tail')",
        "INSERT INTO post_output_receipt(session_id,receipt) VALUES ('tail','{}')",
    ] {
        f.db.exec_batch_for_test(&format!("SAVEPOINT invalid; {update}"))
            .unwrap();
        let center = f.snapshot(10);
        let run = &center.history[0];
        assert_eq!(run.state, "cancelled", "{update}");
        assert_eq!(stage(run, "commit").state, "cancelled", "{update}");
        assert_eq!(stage(run, "commit").detail, None, "{update}");
        assert_eq!(center.summary.failed, 0, "{update}");
        f.db.exec_batch_for_test("ROLLBACK TO invalid; RELEASE invalid")
            .unwrap();
    }
    let manifest = f.dir.path().join("missing-manifest.json");
    f.db.set_split_manifest("tail", manifest.to_str()).unwrap();
    assert_ne!(stage(&f.snapshot(10).history[0], "commit").state, "done");
}

#[test]
fn shared_auto_history_and_bound_history_retry_the_right_split_after_restart() {
    for bind in [false, true] {
        let mut f = Fixture::new();
        f.clip("a", "a", 0, 0, "failed");
        f.clip("a", "tail", 0, 1, "failed");
        if bind {
            for _ in 0..2 {
                f.db.bind_split_post_task("a", 1, "tail").unwrap();
            }
            let events =
                f.db.task_event_page(&["session:tail".into()], None, 10)
                    .unwrap();
            assert_eq!(events.events.len(), 1);
            assert_eq!(events.events[0].task_id, "auto:a:1");
        }
        f = f.reopen();
        let history = f.db.task_history(10).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(
            history[0].session_id.as_deref(),
            Some(if bind { "tail" } else { "a" })
        );
        let center = f.snapshot(10);
        let run = &center.history[0];
        assert_eq!(run.tasks.len(), 2);
        assert_eq!(run.state, "failed");
        assert_eq!(center.incidents[0].task_id.as_deref(), Some("auto:a:0"));
        let first = f.check_target(run, "auto:a:0", "a", 1, 2);
        let last = f.check_target(run, "auto:a:1", "tail", 2, 2);
        assert!(first.verify(&f.db, &f.session("tail")).is_err());
        assert!(last.verify(&f.db, &f.session("a")).is_err());
        f.retry("a", "done");
        f = f.reopen();
        let after = f.snapshot(10);
        assert_eq!(after.history[0].state, "partial");
        assert_eq!(after.incidents.len(), 1);
        assert_eq!(after.incidents[0].task_id.as_deref(), Some("auto:a:1"));
        f.check_target(&after.history[0], "auto:a:1", "tail", 2, 2);
        f.retry("tail", "failed");
        assert!(last.verify(&f.db, &f.session("tail")).is_err());
        f.check_target(
            &f.snapshot(10).history[0],
            "manual:tail:retry:failed",
            "tail",
            2,
            2,
        );
        f.retry("tail", "done");
        let done = f.snapshot(10);
        assert_eq!(done.history[0].state, "done");
        assert_eq!(done.summary.failed, 0);
        assert!(done.incidents.is_empty());
        assert_eq!(f.db.task_history(10).unwrap().len(), 5);
    }
}

#[test]
fn upgrade_split_shifts_confirmation_and_preserves_third_after_retrying_fifth() {
    for bind in [false, true] {
        let mut f = Fixture::new();
        f.clip("a", "a", 0, 0, "done");
        f.clip("b", "b", 1, 0, "failed");
        f.clip("b", "mid", 1, 1, "done");
        f.clip("b", "last", 1, 2, "failed");
        if bind {
            f.db.bind_split_post_task("b", 1, "mid").unwrap();
            f.db.bind_split_post_task("b", 2, "last").unwrap();
        }
        let before = f.check_target(&f.snapshot(10).history[0], "auto:b:2", "last", 4, 4);
        f.db.shift_group_clip_indices_if_needed("a", 0, 1, &[])
            .unwrap();
        f.clip("a", "a1", 0, 1, "done");
        assert!(before.verify(&f.db, &f.session("last")).is_err());
        let center = f.snapshot(10);
        let run = &center.history[0];
        assert_eq!(run.tasks.len(), 5);
        assert_eq!(run.state, "partial");
        assert_eq!(run.tasks[2].message.as_deref(), Some("result b"));
        assert_eq!(run.tasks[4].message.as_deref(), Some("result last"));
        f.check_target(run, "auto:b:0", "b", 3, 5);
        f.check_target(run, "auto:b:2", "last", 5, 5);
        f.retry("last", "done");
        f = f.reopen();
        let after = f.snapshot(10);
        assert_eq!(after.incidents[0].task_id.as_deref(), Some("auto:b:0"));
        assert_eq!(
            after.history[0]
                .tasks
                .iter()
                .filter(|t| t.state == "failed")
                .count(),
            1
        );
        f.check_target(&after.history[0], "auto:b:0", "b", 3, 5);
        assert_eq!(f.session("last").post_state, "done");
        assert_eq!(f.session("b").post_state, "failed");
        f.retry("b", "done");
        assert!(f.snapshot(10).incidents.is_empty());
    }
}

#[test]
fn cutoff_uses_actual_failure_through_attention_pagination_export_and_retry() {
    let mut f = Fixture::new();
    f.clip("a", "a", 0, 0, "done");
    f.clip("a", "late", 0, 1, "failed");
    let now = now_ts();
    f.db.exec_batch_for_test(&format!(
        "INSERT INTO record_session(id,room_id,status,started_at,ended_at,file_size)
         VALUES ('newer','r','finished',{now}-200,{now}-150,200),
                ('latest','r','finished',{now}-100,{now}-50,200)"
    ))
    .unwrap();
    f = f.reopen();
    for limit in [1, 10] {
        let c = f.snapshot(limit);
        assert_eq!(c.summary.failed, 1);
        assert_eq!(c.attention_runs.len(), usize::from(limit == 1));
        assert_eq!(c.incidents.len(), 1);
        assert_eq!(c.incidents[0].at, f.finished);
        assert_eq!(c.incidents[0].task_id.as_deref(), Some("auto:a:1"));
        let run = c
            .history
            .iter()
            .chain(&c.attention_runs)
            .find(|r| r.id == "session:a")
            .unwrap();
        assert!(run.failed_recently);
        assert_eq!(run.capture_ended_at, Some(f.closed));
        assert_eq!(run.ended_at, Some(f.finished));
        f.check_target(run, "auto:a:1", "late", 2, 2);
    }
    f.db.exec_batch_for_test(&format!(
        "INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at)
         VALUES('export','danmaku','ass','done','late','r',{now}-1,{now})"
    ))
    .unwrap();
    let top = f.snapshot(1);
    assert!(top.attention_runs.is_empty());
    assert_eq!(top.history[0].id, "session:a");
    assert_eq!(top.history[0].capture_ended_at, Some(f.closed));
    assert_eq!(top.history[0].ended_at, Some(now));
    assert_eq!(top.incidents[0].at, f.finished);
    f.retry("late", "done");
    f = f.reopen();
    let recovered = f.snapshot(1);
    assert_eq!(recovered.history[0].state, "done");
    assert_eq!(recovered.summary.failed, 0);
    assert!(recovered.incidents.is_empty() && recovered.attention_runs.is_empty());
}

#[test]
fn split_results_and_cancelled_tail_survive_independent_retries_and_missing_history() {
    for (first, last, state) in [
        ("done", "failed", "partial"),
        ("failed", "done", "partial"),
        ("done", "cancelled", "cancelled"),
        ("failed", "cancelled", "failed"),
        ("cancelled", "cancelled", "cancelled"),
    ] {
        let mut f = Fixture::new();
        f.clip("a", "a", 0, 0, first);
        f.clip("a", "tail", 0, 1, last);
        let c = f.snapshot(10);
        assert_eq!(c.history[0].state, state);
        assert_eq!(c.history[0].tasks[0].state, first);
        assert_eq!(c.history[0].tasks[1].state, last);
        assert_eq!(
            c.incidents.len(),
            usize::from(first == "failed" || last == "failed")
        );
        if last != "cancelled" {
            continue;
        }
        if first != "done" {
            f.retry("a", "done");
        }
        for missing in [false, true] {
            if missing {
                f.db.exec_batch_for_test("DELETE FROM task_history WHERE id='auto:a:1'")
                    .unwrap();
            }
            f = f.reopen();
            let c = f.snapshot(10);
            assert_eq!(c.summary.failed, 0);
            assert!(c.incidents.is_empty());
            let run = &c.history[0];
            assert_eq!(run.state, "cancelled");
            assert_eq!(run.stages[2].state, "cancelled");
            let tail = run.tasks.iter().find(|t| t.state == "cancelled").unwrap();
            assert_eq!(tail.id, if missing { "post:tail" } else { "auto:a:1" });
            assert_eq!(tail.session_id.as_deref(), Some("tail"));
            assert_eq!(tail.clip_index, Some(2));
            // 媒体库仍可按单片重试取消项。
            assert_eq!(
                crate::commands::post_retry_source(&f.db, &f.session("tail")).unwrap(),
                f.dir.path().join("tail.flv")
            );
        }
        f.retry("tail", "done");
        assert_eq!(f.snapshot(10).history[0].state, "done");
    }
}

#[test]
fn sparse_history_rejects_unverified_or_duplicate_slots_and_keeps_synthetic_failure() {
    let f = Fixture::new();
    f.clip("a", "a", 0, 0, "failed");
    f.clip("a", "lost", 0, 1, "failed");
    f.clip("a", "third", 0, 2, "failed");
    let before = f.check_target(&f.snapshot(10).history[0], "auto:a:1", "lost", 2, 3);
    f.db.delete_session("lost").unwrap();
    let sparse = f.snapshot(10);
    let run = &sparse.history[0];
    f.check_target(run, "auto:a:0", "a", 1, 3);
    f.check_target(run, "auto:a:2", "third", 3, 3);
    let unknown = run.tasks.iter().find(|t| t.id == "auto:a:1").unwrap();
    assert_eq!(unknown.session_id, None);
    assert_eq!(unknown.post_retry_eligible, Some(false));
    assert!(before.verify(&f.db, &f.session("a")).is_err());
    f.clip("upgrade", "upgrade", 1, 0, "done");
    f.db.exec_batch_for_test(
        "DELETE FROM task_history WHERE id='auto:a:2';
         INSERT INTO task_history(id,kind,title,state,session_id,started_at,finished_at)
         VALUES('auto:a:unknown:2','post','third.flv','failed','a',20,30)",
    )
    .unwrap();
    let after = f.snapshot(10);
    let run = &after.history[0];
    for id in ["auto:a:1", "auto:a:unknown:2"] {
        let missing = run.tasks.iter().find(|t| t.id == id).unwrap();
        assert_eq!(missing.session_id, None);
        assert_eq!(missing.post_retry_eligible, Some(false));
    }
    let synthetic = run.tasks.iter().find(|t| t.id == "post:third").unwrap();
    assert_eq!(synthetic.session_id.as_deref(), Some("third"));
    assert_eq!(synthetic.clip_index, Some(3));
    assert_eq!(synthetic.post_retry_eligible, Some(true));
    assert_eq!(synthetic.finished_at, Some(f.closed));
    f.db.exec_batch_for_test("UPDATE record_session SET clip_index=2 WHERE id='upgrade'")
        .unwrap();
    let duplicate = f.snapshot(10);
    assert_eq!(
        duplicate.history[0]
            .tasks
            .iter()
            .find(|t| t.id == "post:third")
            .unwrap()
            .post_retry_eligible,
        Some(false)
    );
}
