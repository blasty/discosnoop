//! Who is allowed to scream, and under which slug.
//!
//! An admin binds a Discord user to a shellglass slug once; that binding is both the
//! authorization ("may this account broadcast at all?") and the naming ("where?").
//! This is the only state that outlives the process.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

use anyhow::{bail, Context, Result};
use serenity::model::id::UserId;

pub struct Bindings {
    path: PathBuf,
    map: RwLock<HashMap<UserId, String>>,
}

impl Bindings {
    pub fn load(path: PathBuf) -> Result<Self> {
        let map = match std::fs::read_to_string(&path) {
            Ok(text) => {
                // JSON object keys are strings; UserId is a u64 newtype.
                let raw: HashMap<String, String> =
                    serde_json::from_str(&text).with_context(|| format!("parsing {path:?}"))?;
                raw.into_iter()
                    .map(|(k, v)| {
                        let id = k.parse().with_context(|| format!("bad user id {k:?}"))?;
                        Ok((UserId::new(id), v))
                    })
                    .collect::<Result<_>>()?
            },
            // First run. Any other error (permissions, a directory in the way) must
            // surface — silently starting empty would drop everyone's binding.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {path:?}")),
        };
        println!("{} binding(s) from {}", map.len(), path.display());
        Ok(Self {
            path,
            map: RwLock::new(map),
        })
    }

    pub fn get(&self, user: UserId) -> Option<String> {
        self.map.read().unwrap().get(&user).cloned()
    }

    /// Bind `user` to `slug`. Fails if another user already holds that slug — without
    /// this check the bindings would be decorative and slugs squattable.
    pub fn bind(&self, user: UserId, slug: &str) -> Result<()> {
        {
            let mut map = self.map.write().unwrap();
            if let Some((other, _)) = map.iter().find(|(u, s)| **u != user && s.as_str() == slug) {
                bail!("`{slug}` is already bound to <@{other}>");
            }
            map.insert(user, slug.to_owned());
        }
        self.save()
    }

    pub fn unbind(&self, user: UserId) -> Result<bool> {
        let removed = self.map.write().unwrap().remove(&user).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn list(&self) -> Vec<(UserId, String)> {
        let mut all: Vec<_> = self
            .map
            .read()
            .unwrap()
            .iter()
            .map(|(u, s)| (*u, s.clone()))
            .collect();
        all.sort_by(|a, b| a.1.cmp(&b.1));
        all
    }

    // ponytail: whole-file rewrite per change — fine for tens of bindings, revisit at thousands.
    fn save(&self) -> Result<()> {
        let raw: HashMap<String, String> = self
            .map
            .read()
            .unwrap()
            .iter()
            .map(|(u, s)| (u.to_string(), s.clone()))
            .collect();
        let json = serde_json::to_string_pretty(&raw)?;

        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {dir:?}"))?;
        }
        // Write-then-rename: a crash mid-write must not truncate the one file that
        // holds every binding. Same directory, so the rename is atomic.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json).with_context(|| format!("writing {tmp:?}"))?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("renaming into {:?}", self.path))
    }
}

/// `$XDG_STATE_HOME/discosnoop/bindings.json`, or the `--bindings` override.
///
/// Lifted from shellglass's `state_key_path()` (src/ssh.rs) — same resolution, no
/// dependency. State rather than config: the bot writes this, nobody hand-edits it.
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
    let base = base.context("no user state directory available for bindings.json")?;
    Ok(base.join("discosnoop").join("bindings.json"))
}

/// systemd's `StateDirectory=discosnoop` exports this; prefer it when present so a
/// hardened unit (which has no HOME) still finds its bindings.
pub fn resolve_path(arg: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = arg {
        return Ok(p);
    }
    if let Some(dir) = std::env::var_os("STATE_DIRECTORY") {
        return Ok(Path::new(&dir).join("bindings.json"));
    }
    default_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("discosnoop-test-{name}/bindings.json"));
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
        p
    }

    #[test]
    fn bindings_survive_a_restart() {
        let path = temp("persist");
        let b = Bindings::load(path.clone()).unwrap();
        b.bind(UserId::new(7), "doskop").unwrap();
        drop(b);

        // The whole point of the file: a redeploy must not silently un-authorize
        // everyone.
        let b = Bindings::load(path).unwrap();
        assert_eq!(b.get(UserId::new(7)).as_deref(), Some("doskop"));
        assert_eq!(b.get(UserId::new(8)), None);
    }

    #[test]
    fn a_slug_cannot_be_squatted() {
        let b = Bindings::load(temp("squat")).unwrap();
        b.bind(UserId::new(7), "doskop").unwrap();

        assert!(b.bind(UserId::new(8), "doskop").is_err());
        assert_eq!(b.get(UserId::new(8)), None);

        // Rebinding yourself to your own slug is not squatting.
        b.bind(UserId::new(7), "doskop").unwrap();
        // Nor is taking it over once the holder releases it.
        b.unbind(UserId::new(7)).unwrap();
        b.bind(UserId::new(8), "doskop").unwrap();
        assert_eq!(b.get(UserId::new(8)).as_deref(), Some("doskop"));
    }

    #[test]
    fn unbind_reports_whether_anything_changed() {
        let b = Bindings::load(temp("unbind")).unwrap();
        assert!(!b.unbind(UserId::new(7)).unwrap());
        b.bind(UserId::new(7), "doskop").unwrap();
        assert!(b.unbind(UserId::new(7)).unwrap());
        assert_eq!(b.get(UserId::new(7)), None);
    }

    #[test]
    fn missing_file_starts_empty_but_bad_json_is_an_error() {
        let path = temp("badjson");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        // Starting empty here would silently un-authorize everyone — fail loudly.
        assert!(Bindings::load(path).is_err());
    }
}
