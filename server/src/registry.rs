//! Who may broadcast, under which slug, and by which credential.
//!
//! The **slug is the primary key** — one entry per broadcaster, holding an optional
//! Discord user and an optional push id. Either credential resolves to the same slug, so
//! you can scream from a voice channel or from your desk at the same URL, switching by
//! takeover.
//!
//! Keying by slug is what lets this stay one namespace. shellglass has to split every
//! command and route into `by-id` / `by-slug` forms (`shellglass/src/cli.rs:98`) because
//! there an un-aliased slug *is* a session id, so a lookup that guessed could act on the
//! wrong thing. Here ids are values, never keys, and the ambiguity doesn't exist.
//!
//! This is the only state that outlives the process.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

use anyhow::{Context, Result, bail};
use discosnoop_proto as proto;
use serde::{Deserialize, Serialize};
use serenity::model::id::UserId;

/// Bumped only when the on-disk shape changes incompatibly. A versioned envelope means a
/// future change fails loudly instead of being misread as the current shape.
const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Discord user allowed to `/scream` at this slug.
    #[serde(default)]
    pub discord_uid: Option<UserId>,
    /// Push id (`proto::push_id`) allowed to stream here from a local screamer.
    #[serde(default)]
    pub session_id: Option<String>,
}

impl Entry {
    /// An entry with no credentials authorizes nobody, so it is deleted rather than kept
    /// as a tombstone.
    fn is_empty(&self) -> bool {
        self.discord_uid.is_none() && self.session_id.is_none()
    }
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    users: HashMap<String, Entry>,
}

/// What a write would collide with. The API turns these into 409s naming the other slug;
/// the Discord commands move the credential instead, because a human admin can see the
/// result and a script cannot.
#[derive(Debug, PartialEq)]
pub enum Conflict {
    Uid(String),
    Session(String),
}

pub struct Registry {
    path: PathBuf,
    users: RwLock<HashMap<String, Entry>>,
}

impl Registry {
    pub fn load(path: PathBuf) -> Result<Self> {
        let users = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let file: File =
                    serde_json::from_str(&text).with_context(|| format!("parsing {path:?}"))?;
                if file.version != VERSION {
                    bail!("{path:?} has unsupported version {}", file.version);
                }
                for (slug, e) in &file.users {
                    proto::validate_slug(slug).with_context(|| format!("in {path:?}"))?;
                    if let Some(id) = &e.session_id {
                        proto::validate_id(id).with_context(|| format!("slug {slug:?}"))?;
                    }
                }
                file.users
            }
            // First run. Any other error (permissions, a directory in the way) must
            // surface — silently starting empty would un-authorize everyone.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {path:?}")),
        };
        println!("{} registration(s) from {}", users.len(), path.display());
        Ok(Self {
            path,
            users: RwLock::new(users),
        })
    }

    /// The slug a Discord user may broadcast at.
    ///
    // ponytail: linear scan, once per command — never per frame. Index it if a profile
    // ever says so.
    pub fn slug_for_uid(&self, uid: UserId) -> Option<String> {
        self.users
            .read()
            .unwrap()
            .iter()
            .find(|(_, e)| e.discord_uid == Some(uid))
            .map(|(slug, _)| slug.clone())
    }

    /// The slug a push id may stream at.
    pub fn slug_for_session(&self, id: &str) -> Option<String> {
        self.users
            .read()
            .unwrap()
            .iter()
            .find(|(_, e)| e.session_id.as_deref() == Some(id))
            .map(|(slug, _)| slug.clone())
    }

    pub fn get(&self, slug: &str) -> Option<Entry> {
        self.users.read().unwrap().get(slug).cloned()
    }

    pub fn list(&self) -> Vec<(String, Entry)> {
        let mut all: Vec<_> = self
            .users
            .read()
            .unwrap()
            .iter()
            .map(|(s, e)| (s.clone(), e.clone()))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// Merge credentials into `slug`, creating the entry if needed.
    ///
    /// `None` leaves a field untouched; `Some(None)` clears it. That three-state shape is
    /// what the API's PUT needs: enrollment writes the Discord uid at signup and the push
    /// id later, and neither call may clobber the other.
    ///
    /// `force` moves a credential that already lives under another slug (Discord admin
    /// commands) instead of refusing (the API).
    pub fn upsert(
        &self,
        slug: &str,
        discord_uid: Option<Option<UserId>>,
        session_id: Option<Option<String>>,
        force: bool,
    ) -> Result<Result<(), Conflict>> {
        proto::validate_slug(slug)?;
        if let Some(Some(id)) = &session_id {
            proto::validate_id(id)?;
        }

        {
            let mut users = self.users.write().unwrap();

            // Any other slug already holding these credentials.
            let uid_at = discord_uid.flatten().and_then(|uid| {
                users
                    .iter()
                    .find(|(s, e)| s.as_str() != slug && e.discord_uid == Some(uid))
                    .map(|(s, _)| s.clone())
            });
            let sid_at = session_id.as_ref().and_then(|s| s.as_ref()).and_then(|id| {
                users
                    .iter()
                    .find(|(s, e)| {
                        s.as_str() != slug && e.session_id.as_deref() == Some(id.as_str())
                    })
                    .map(|(s, _)| s.clone())
            });

            if !force {
                if let Some(other) = uid_at {
                    return Ok(Err(Conflict::Uid(other)));
                }
                if let Some(other) = sid_at {
                    return Ok(Err(Conflict::Session(other)));
                }
            } else {
                // Move: strip the credential from wherever it was, dropping any entry
                // left with nothing.
                for other in [uid_at, sid_at].into_iter().flatten() {
                    if let Some(e) = users.get_mut(&other) {
                        if discord_uid.flatten().is_some() && e.discord_uid == discord_uid.flatten()
                        {
                            e.discord_uid = None;
                        }
                        if let Some(Some(id)) = &session_id
                            && e.session_id.as_deref() == Some(id.as_str())
                        {
                            e.session_id = None;
                        }
                    }
                    if users.get(&other).is_some_and(Entry::is_empty) {
                        users.remove(&other);
                    }
                }
            }

            let entry = users.entry(slug.to_owned()).or_default();
            if let Some(uid) = discord_uid {
                entry.discord_uid = uid;
            }
            if let Some(id) = session_id {
                entry.session_id = id;
            }
            if entry.is_empty() {
                users.remove(slug);
            }
        }
        self.save()?;
        Ok(Ok(()))
    }

    /// Remove an entry entirely. Returns whether anything was there.
    pub fn remove(&self, slug: &str) -> Result<bool> {
        let removed = self.users.write().unwrap().remove(slug).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    /// Clear a Discord user wherever it lives. Returns the slug it was cleared from.
    pub fn clear_uid(&self, uid: UserId) -> Result<Option<String>> {
        self.clear(|e| e.discord_uid == Some(uid), |e| e.discord_uid = None)
    }

    /// Clear a push id wherever it lives. Returns the slug it was cleared from.
    pub fn clear_session(&self, id: &str) -> Result<Option<String>> {
        self.clear(
            |e| e.session_id.as_deref() == Some(id),
            |e| e.session_id = None,
        )
    }

    fn clear(
        &self,
        matches: impl Fn(&Entry) -> bool,
        strip: impl Fn(&mut Entry),
    ) -> Result<Option<String>> {
        let found = {
            let mut users = self.users.write().unwrap();
            let Some(slug) = users
                .iter()
                .find(|(_, e)| matches(e))
                .map(|(s, _)| s.clone())
            else {
                return Ok(None);
            };
            if let Some(e) = users.get_mut(&slug) {
                strip(e);
                if e.is_empty() {
                    users.remove(&slug);
                }
            }
            slug
        };
        self.save()?;
        Ok(Some(found))
    }

    // ponytail: whole-file rewrite per change — fine for tens of entries, revisit at thousands.
    fn save(&self) -> Result<()> {
        let file = File {
            version: VERSION,
            users: self.users.read().unwrap().clone(),
        };
        let json = serde_json::to_string_pretty(&file)?;

        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {dir:?}"))?;
        }
        // Write-then-rename: a crash mid-write must not truncate the one file that holds
        // every registration. Same directory, so the rename is atomic.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json).with_context(|| format!("writing {tmp:?}"))?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("renaming into {:?}", self.path))
    }
}

/// `$XDG_STATE_HOME/discosnoop/registry.json`, or the `--registry` override.
///
/// Same resolution as shellglass's `state_key_path()` (src/ssh.rs), with no dependency.
/// State rather than config: the server writes this, nobody hand-edits it.
pub fn default_path() -> Result<PathBuf> {
    let mut base = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    #[cfg(windows)]
    if base.is_none() {
        base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .map(PathBuf::from);
    }
    if base.is_none() {
        base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state"));
    }
    let base = base.context("no user state directory available for registry.json")?;
    Ok(base.join("discosnoop").join("registry.json"))
}

/// systemd's `StateDirectory=discosnoop` exports this; prefer it when present so a
/// hardened unit (which has no HOME) still finds its registry.
pub fn resolve_path(arg: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = arg {
        return Ok(p);
    }
    if let Some(dir) = std::env::var_os("STATE_DIRECTORY") {
        return Ok(Path::new(&dir).join("registry.json"));
    }
    default_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "bec0123e038190a967d557123fd73f2fda8e76031cf7f765379c4c546b8a9ccd";
    const ID2: &str = "3589745561801719eacc2ed52f335ad7ca73b7ac906d1140ff63c47e9e6581bb";

    fn temp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("discosnoop-test-{name}/registry.json"));
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
        p
    }

    fn uid(n: u64) -> Option<Option<UserId>> {
        Some(Some(UserId::new(n)))
    }
    fn sid(id: &str) -> Option<Option<String>> {
        Some(Some(id.to_owned()))
    }

    #[test]
    fn both_credentials_resolve_to_one_slug() {
        let r = Registry::load(temp("resolve")).unwrap();
        r.upsert("doskop", uid(7), sid(ID), false).unwrap().unwrap();

        assert_eq!(r.slug_for_uid(UserId::new(7)).as_deref(), Some("doskop"));
        assert_eq!(r.slug_for_session(ID).as_deref(), Some("doskop"));
        assert_eq!(r.slug_for_uid(UserId::new(8)), None);
        assert_eq!(r.slug_for_session(ID2), None);
    }

    #[test]
    fn upsert_merges_rather_than_replaces() {
        // The enrollment flow: uid at signup, session id later. The second write must not
        // clobber the first, or every enrolled user silently loses Discord access.
        let r = Registry::load(temp("merge")).unwrap();
        r.upsert("doskop", uid(7), None, false).unwrap().unwrap();
        r.upsert("doskop", None, sid(ID), false).unwrap().unwrap();

        let e = r.get("doskop").unwrap();
        assert_eq!(e.discord_uid, Some(UserId::new(7)));
        assert_eq!(e.session_id.as_deref(), Some(ID));
    }

    #[test]
    fn explicit_none_clears_one_field() {
        let r = Registry::load(temp("clear")).unwrap();
        r.upsert("doskop", uid(7), sid(ID), false).unwrap().unwrap();
        r.upsert("doskop", Some(None), None, false)
            .unwrap()
            .unwrap();

        let e = r.get("doskop").unwrap();
        assert_eq!(e.discord_uid, None);
        assert_eq!(
            e.session_id.as_deref(),
            Some(ID),
            "untouched field survives"
        );
    }

    #[test]
    fn conflicts_are_reported_but_force_moves() {
        let r = Registry::load(temp("conflict")).unwrap();
        r.upsert("doskop", uid(7), sid(ID), false).unwrap().unwrap();

        // A script must be told rather than silently stealing someone's registration.
        assert_eq!(
            r.upsert("other", uid(7), None, false).unwrap(),
            Err(Conflict::Uid("doskop".into()))
        );
        assert_eq!(
            r.upsert("other", None, sid(ID), false).unwrap(),
            Err(Conflict::Session("doskop".into()))
        );
        assert_eq!(r.get("other"), None, "a refused upsert writes nothing");

        // An admin moving a credential is how aliasing works: allow-list at the default
        // slug, then move it to a pretty one.
        r.upsert("other", None, sid(ID), true).unwrap().unwrap();
        assert_eq!(r.slug_for_session(ID).as_deref(), Some("other"));
        assert_eq!(r.get("doskop").unwrap().session_id, None);
        assert_eq!(r.get("doskop").unwrap().discord_uid, Some(UserId::new(7)));
    }

    #[test]
    fn an_entry_with_no_credentials_is_deleted() {
        let r = Registry::load(temp("empty")).unwrap();
        r.upsert("doskop", uid(7), None, false).unwrap().unwrap();
        assert_eq!(
            r.clear_uid(UserId::new(7)).unwrap().as_deref(),
            Some("doskop")
        );
        assert_eq!(r.get("doskop"), None, "no tombstones");

        // Moving the last credential away also removes the source entry.
        r.upsert("a", None, sid(ID), false).unwrap().unwrap();
        r.upsert("b", None, sid(ID), true).unwrap().unwrap();
        assert_eq!(r.get("a"), None);
    }

    #[test]
    fn registrations_survive_a_restart() {
        let path = temp("persist");
        let r = Registry::load(path.clone()).unwrap();
        r.upsert("doskop", uid(7), sid(ID), false).unwrap().unwrap();
        drop(r);

        let r = Registry::load(path).unwrap();
        assert_eq!(r.slug_for_uid(UserId::new(7)).as_deref(), Some("doskop"));
        assert_eq!(r.slug_for_session(ID).as_deref(), Some("doskop"));
    }

    #[test]
    fn a_corrupt_or_future_file_is_an_error() {
        let path = temp("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // Starting empty here would silently un-authorize everyone — fail loudly.
        std::fs::write(&path, "{ not json").unwrap();
        assert!(Registry::load(path.clone()).is_err());

        std::fs::write(&path, r#"{"version":99,"users":{}}"#).unwrap();
        assert!(Registry::load(path.clone()).is_err(), "future version");

        // A malformed id on disk must not become an un-pushable entry.
        std::fs::write(
            &path,
            r#"{"version":1,"users":{"doskop":{"session_id":"nope"}}}"#,
        )
        .unwrap();
        assert!(Registry::load(path).is_err());
    }

    #[test]
    fn bad_slugs_and_ids_are_rejected() {
        let r = Registry::load(temp("validate")).unwrap();
        assert!(r.upsert("a/b", uid(7), None, false).is_err());
        assert!(r.upsert("", uid(7), None, false).is_err());
        assert!(r.upsert("ok", None, sid("short"), false).is_err());
    }
}
