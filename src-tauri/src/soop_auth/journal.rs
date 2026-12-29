//! A write-ahead reference list scoped to one local profile. Recovery runs before
//! the first login task. Never enumerate or remove unrelated OS credentials.
use super::{storage, vault, Db, Result, Saved};
use std::collections::HashSet;

fn bare(k: &str) -> &str {
    k.strip_prefix(['!', '?']).unwrap_or(k)
}
fn valid(k: &str) -> Result<()> {
    uuid::Uuid::parse_str(k)
        .ok()
        .filter(|id| id.to_string() == k)
        .map(|_| ())
        .ok_or_else(storage)
}
pub(super) fn track(db: &Db, k: Option<&str>) -> Result<()> {
    if let Some(k) = k {
        let k = bare(k);
        valid(k)?;
        db.soop_vault_track(k, &vault::service()?)?;
    }
    Ok(())
}
pub(super) fn put(db: &Db, data: &[u8]) -> Result<String> {
    let k = uuid::Uuid::new_v4().to_string();
    track(db, Some(&k))?;
    if let Err(err) = vault::put(&k, data) {
        // 仅撤销本次新建 UUID。系统拒绝删除时保留写前记录，启动后再对账。
        let _ = remove(db, &k);
        return Err(err);
    }
    Ok(k)
}
pub(super) fn committed(db: &Db, k: Option<&str>) {
    if let Some(k) = k {
        if vault::service()
            .and_then(|profile| db.soop_vault_done(k, &profile))
            .is_err()
        {
            tracing::warn!("SOOP 凭据状态将在下次启动时核对");
        }
    }
}
pub(super) fn remove(db: &Db, k: &str) -> Result<()> {
    let k = bare(k);
    vault::delete(k)?;
    db.soop_vault_done(k, &vault::service()?)
}
pub(super) fn retire(db: &Db, k: Option<&str>) {
    if k.is_some_and(|v| remove(db, v).is_err()) {
        tracing::warn!("SOOP 旧凭据将在下次启动时重试清理");
    }
}
fn reconcile(db: &Db, profile: &str, delete: impl Fn(&str) -> Result<()>) -> Result<()> {
    let crate::db::SoopVaultSnapshot {
        pending,
        login: raw,
        rooms,
    } = db.soop_vault_snapshot(profile)?;
    let mut active = HashSet::new();
    for r in &rooms {
        let k = bare(r);
        valid(k)?;
        active.insert(k);
    }
    let login = raw
        .as_deref()
        .map(Saved::parse)
        .transpose()?
        .and_then(|s| s.reference);
    if let Some(k) = login.as_deref() {
        valid(k)?;
        active.insert(k);
    }
    let mut blocked = false;
    for key in pending {
        if valid(&key).is_err() || (!active.contains(key.as_str()) && delete(&key).is_err()) {
            blocked = true;
            continue;
        }
        db.soop_vault_done(&key, profile)?;
    }
    if blocked {
        Err(storage())
    } else {
        Ok(())
    }
}
pub(super) fn recover(db: &Db) -> bool {
    if vault::service()
        .and_then(|profile| reconcile(db, &profile, vault::delete))
        .is_err()
    {
        tracing::warn!("SOOP 凭据对账未完成，保留未确认项。请检查系统凭据库后重启");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soop_journal_protects_live_locked_suspended_and_other_profiles() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        let ids: Vec<_> = (0..6).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        for k in &ids[..5] {
            db.soop_vault_track(k, "A").unwrap()
        }
        db.soop_vault_track(&ids[5], "B").unwrap();
        for (idx, prefix) in ["", "!", "?"].iter().enumerate() {
            db.set_setting(
                &format!("soop.room.{idx}"),
                &format!("{prefix}{}", ids[idx]),
            )
            .unwrap()
        }
        let saved = Saved {
            reference: Some(ids[3].clone()),
            ..Default::default()
        };
        let row = crate::db::CredentialRow {
            platform: "soop".into(),
            uid: "sample".into(),
            account_id: String::new(),
            account_name: String::new(),
            avatar: None,
            status: "expired".into(),
            updated_at: 1,
            cookie: saved.encode().unwrap(),
        };
        db.save_login(&row, None).unwrap();
        db.set_setting("soop.room.unknown", "invalid").unwrap();
        assert!(reconcile(&db, "A", |_| panic!()).is_err());
        db.set_setting("soop.room.unknown", "").unwrap();
        assert!(reconcile(&db, "A", |k| {
            assert_eq!(k, ids[4]);
            Err(storage())
        })
        .is_err());
        assert_eq!(
            db.soop_vault_snapshot("A").unwrap().pending,
            vec![ids[4].clone()]
        );
        drop(db);
        // Reopening the exact same database must retry only the uncommitted item.
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        reconcile(&db, "A", |k| {
            assert_eq!(k, ids[4]);
            Ok(())
        })
        .unwrap();
        reconcile(&db, "A", |_| panic!()).unwrap();
        assert_eq!(db.soop_vault_snapshot("B").unwrap().pending.len(), 1);
    }
}
