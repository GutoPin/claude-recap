//! Finds the Claude Code data directory and loads every session in it,
//! grouped by the folder it was started in.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde::Serialize;

use crate::parse::{Session, Tokens, parse_session};
use crate::skills::{self, Skill};

#[derive(Debug, Serialize)]
pub struct Folder {
    /// Real path of the folder, or the encoded directory name when no
    /// session recorded one.
    pub path: String,
    /// Newest first.
    pub sessions: Vec<Session>,
}

/// A window of time to recap, counted back from now.
#[derive(Debug, Clone, Copy, PartialEq, Default, clap::ValueEnum)]
pub enum Period {
    #[default]
    All,
    Today,
    Week,
    Month,
    Year,
}

impl Period {
    pub fn next(self) -> Period {
        match self {
            Period::All => Period::Today,
            Period::Today => Period::Week,
            Period::Week => Period::Month,
            Period::Month => Period::Year,
            Period::Year => Period::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Period::All => "all time",
            Period::Today => "today",
            Period::Week => "last 7 days",
            Period::Month => "last 30 days",
            Period::Year => "last 12 months",
        }
    }

    /// When the period starts; `Today` starts at midnight in `tz`.
    pub fn since<Tz: TimeZone>(self, now: DateTime<Utc>, tz: &Tz) -> Option<DateTime<Utc>> {
        let days = match self {
            Period::All => return None,
            Period::Today => {
                let midnight = now.with_timezone(tz).date_naive().and_hms_opt(0, 0, 0)?;
                return tz
                    .from_local_datetime(&midnight)
                    .earliest()
                    .map(|at| at.with_timezone(&Utc));
            }
            Period::Week => 7,
            Period::Month => 30,
            Period::Year => 365,
        };
        Some(now - TimeDelta::days(days))
    }
}

/// The folders with sessions active since `since`, holding only those sessions.
pub fn active_since(folders: &[Folder], since: Option<DateTime<Utc>>) -> Vec<Folder> {
    folders
        .iter()
        .map(|f| Folder {
            path: f.path.clone(),
            sessions: f
                .sessions
                .iter()
                .filter(|s| since.is_none_or(|t| s.ended.is_some_and(|e| e >= t)))
                .cloned()
                .collect(),
        })
        .filter(|f| !f.sessions.is_empty())
        .collect()
}

impl Folder {
    pub fn name(&self) -> &str {
        self.path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.path)
    }

    pub fn last_active(&self) -> Option<DateTime<Utc>> {
        self.sessions.iter().filter_map(|s| s.ended).max()
    }

    pub fn cost_usd(&self) -> Option<f64> {
        let costs: Vec<f64> = self.sessions.iter().filter_map(|s| s.cost_usd).collect();
        (!costs.is_empty()).then(|| costs.iter().sum())
    }

    pub fn tokens(&self) -> Tokens {
        let mut total = Tokens::default();
        self.sessions.iter().for_each(|s| total.add(&s.tokens));
        total
    }
}

#[derive(Debug, Serialize)]
pub struct Library {
    /// The Claude Code data directories read, one per profile.
    #[serde(skip)]
    pub roots: Vec<PathBuf>,
    /// Most recently active first.
    pub folders: Vec<Folder>,
    /// Filled on first use: finding skills can take seconds when a project
    /// sits on a slow mount, and the folder list should not wait for it.
    #[serde(serialize_with = "skills_of")]
    pub skills: OnceLock<Vec<Skill>>,
}

fn skills_of<S: serde::Serializer>(cell: &OnceLock<Vec<Skill>>, s: S) -> Result<S::Ok, S::Error> {
    cell.get().map_or(&[][..], Vec::as_slice).serialize(s)
}

impl Library {
    pub fn skills(&self) -> &[Skill] {
        self.skills
            .get_or_init(|| skills::discover(&self.roots, &self.folders))
    }
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The directory Claude Code itself uses: `CLAUDE_CONFIG_DIR`, then `~/.claude`.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".claude")))
}

/// The `--dir` values when given. Otherwise every profile: `CLAUDE_CONFIG_DIR`,
/// `~/.claude` and each `~/.claude-*` directory with sessions in it.
pub fn config_dirs(flags: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
    if !flags.is_empty() {
        if let Some(dir) = flags.iter().find(|d| !d.join("projects").is_dir()) {
            return Err(format!("no Claude Code sessions in {}", dir.display()));
        }
        return Ok(flags);
    }
    let mut dirs: Vec<PathBuf> = default_dir().into_iter().collect();
    if let Some(home) = home() {
        dirs.push(home.join(".claude"));
        let mut profiles: Vec<PathBuf> = std::fs::read_dir(&home)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".claude-"))
            .map(|e| e.path())
            .collect();
        profiles.sort();
        dirs.extend(profiles);
    }
    let mut seen = Vec::new();
    dirs.retain(|d| {
        let real = std::fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        let new = d.join("projects").is_dir() && !seen.contains(&real);
        seen.push(real);
        new
    });
    if dirs.is_empty() {
        return Err(
            "no Claude Code sessions in ~/.claude (pass --dir or set CLAUDE_CONFIG_DIR)".into(),
        );
    }
    Ok(dirs)
}

/// The data directory a session was read from: `<root>/projects/<folder>/<id>.jsonl`.
pub fn profile_of(session: &Session) -> Option<&Path> {
    session.file.ancestors().nth(3)
}

pub fn load(roots: &[PathBuf]) -> Result<Library, String> {
    // Keyed by project directory name, so a folder used from two profiles
    // becomes one folder with the sessions of both.
    let mut groups: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for root in roots {
        let projects = root.join("projects");
        let entries =
            std::fs::read_dir(&projects).map_err(|e| format!("{}: {e}", projects.display()))?;
        for entry in entries.flatten() {
            let Ok(files) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            let transcripts = files
                .flatten()
                .map(|f| f.path())
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl"));
            let key = entry.file_name().to_string_lossy().into_owned();
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, files)) => files.extend(transcripts),
                None => groups.push((key, transcripts.collect())),
            }
        }
    }
    groups.retain(|(_, files)| !files.is_empty());

    let all: Vec<&PathBuf> = groups.iter().flat_map(|(_, files)| files).collect();
    let mut parsed = parse_all(&all).into_iter();

    let mut folders: Vec<Folder> = groups
        .iter()
        .filter_map(|(key, files)| {
            let mut sessions: Vec<Session> = parsed.by_ref().take(files.len()).flatten().collect();
            if sessions.is_empty() {
                return None;
            }
            sessions.sort_by(|a, b| b.ended.cmp(&a.ended).then_with(|| a.id.cmp(&b.id)));
            // The directory name is the path with every separator turned into
            // a dash, which cannot be undone, so the path comes from a session.
            let path = sessions
                .iter()
                .find_map(|s| s.cwd.clone())
                .unwrap_or_else(|| key.clone());
            Some(Folder { path, sessions })
        })
        .collect();
    folders.sort_by(|a, b| {
        b.last_active()
            .cmp(&a.last_active())
            .then_with(|| a.path.cmp(&b.path))
    });

    Ok(Library {
        roots: roots.to_vec(),
        folders,
        skills: OnceLock::new(),
    })
}

/// Parses transcripts on all cores, keeping the input order.
fn parse_all(files: &[&PathBuf]) -> Vec<Option<Session>> {
    par_map(files, |f| parse_session(f))
}

/// Runs `f` over `items` on all cores, keeping the input order. Work is
/// handed out one item at a time, so one slow item does not hold up others.
pub fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut out: Vec<Option<R>> = items.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.min(items.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break done };
                        done.push((i, f(item)));
                    }
                })
            })
            .collect();
        for h in handles {
            for (i, r) in h.join().expect("worker panicked") {
                out[i] = Some(r);
            }
        }
    });
    out.into_iter().flatten().collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::parse::tests::{reply, tool, user, write_jsonl};
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A made-up Claude Code data directory that removes itself.
    pub struct Fixture(pub PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn fixture() -> Fixture {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("claude-recap-store-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shop = root.join("projects/-work-shop");

        write_jsonl(
            &shop.join("aaaa-1111.jsonl"),
            &[
                user("2026-03-01T10:00:00Z", "/work/shop", "add a cart page"),
                reply(
                    "2026-03-01T10:00:05Z",
                    "/work/shop",
                    "m1",
                    100,
                    json!([
                        tool("t1", "Edit", json!({"file_path": "/work/shop/src/cart.ts"})),
                        tool("t2", "Bash", json!({"command": "npm test"})),
                        tool("t3", "Skill", json!({"skill": "frontend-design"})),
                    ]),
                ),
                user("2026-03-01T10:20:00Z", "/work/shop", "now the checkout"),
                reply(
                    "2026-03-01T10:20:30Z",
                    "/work/shop",
                    "m2",
                    300,
                    json!([
                        tool("t4", "Edit", json!({"file_path": "/work/shop/src/cart.ts"})),
                        tool(
                            "t5",
                            "Write",
                            json!({"file_path": "/work/shop/src/checkout.ts"})
                        ),
                    ]),
                ),
                json!({"type": "ai-title", "aiTitle": "Cart and checkout"}),
                json!({"type": "cost-state", "totalCostUSD": 3.25, "totalDuration": 1_500_000}),
            ],
        );
        write_jsonl(
            &shop.join("bbbb-2222.jsonl"),
            &[
                user(
                    "2026-03-03T09:00:00Z",
                    "/work/shop",
                    "why is the build failing?",
                ),
                reply(
                    "2026-03-03T09:00:10Z",
                    "/work/shop",
                    "m1",
                    40,
                    json!([
                        tool("t1", "Skill", json!({"skill": "tools:debugging"})),
                        tool("t2", "Skill", json!({"skill": "old-skill"})),
                    ]),
                ),
                json!({"type": "cost-state", "totalCostUSD": 0.75, "totalDuration": 20_000}),
            ],
        );
        write_jsonl(
            &root.join("projects/-work-notes/cccc-3333.jsonl"),
            &[
                user("2026-02-10T18:00:00Z", "/work/notes", "summarize my notes"),
                reply(
                    "2026-02-10T18:00:20Z",
                    "/work/notes",
                    "m1",
                    500,
                    json!([{"type": "text", "text": "here"}]),
                ),
            ],
        );
        write_jsonl(
            &root.join("projects/-work-empty/dddd-4444.jsonl"),
            &[json!({"type": "mode", "mode": "normal"})],
        );
        std::fs::create_dir_all(root.join("projects/-work-shop/memory")).unwrap();

        let skill = |dir: PathBuf, body: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), body).unwrap();
        };
        skill(
            root.join("skills/frontend-design"),
            "---\nname: frontend-design\ndescription: Guidance for distinctive visual design.\n---\n\n# Body\n",
        );
        // A skill symlinked into place, the way installers often leave them.
        let linked = root.join("elsewhere/linked");
        skill(
            linked.clone(),
            "---\nname: linked\ndescription: Reached through a symlink.\n---\n",
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(&linked, root.join("skills/linked")).unwrap();
        skill(
            root.join("skills/unused"),
            "---\nname: unused\ndescription: >\n  Never invoked,\n  spans two lines.\n---\n",
        );
        let plugin = root.join("plugins/cache/market/tools/1.0.0");
        skill(
            plugin.join("skills/debugging"),
            "---\nname: debugging\ndescription: \"Find the root cause: first.\"\n---\n",
        );
        std::fs::write(
            root.join("plugins/installed_plugins.json"),
            json!({"version": 2, "plugins": {"tools@market": [
                {"scope": "user", "installPath": plugin},
                {"scope": "project", "installPath": plugin},
            ]}})
            .to_string(),
        )
        .unwrap();
        Fixture(root)
    }

    #[test]
    fn groups_sessions_by_folder_newest_first() {
        let fx = fixture();
        let lib = load(std::slice::from_ref(&fx.0)).unwrap();

        let folders: Vec<_> = lib
            .folders
            .iter()
            .map(|f| (f.path.as_str(), f.name(), f.sessions.len()))
            .collect();
        assert_eq!(
            folders,
            [("/work/shop", "shop", 2), ("/work/notes", "notes", 1)]
        );

        let shop = &lib.folders[0];
        let titles: Vec<_> = shop.sessions.iter().map(|s| s.name()).collect();
        assert_eq!(titles, ["why is the build failing?", "Cart and checkout"]);
        assert_eq!(shop.cost_usd(), Some(4.0));
        assert_eq!(shop.tokens().output, 440);
        assert_eq!(
            shop.last_active().unwrap().to_rfc3339(),
            "2026-03-03T09:00:10+00:00"
        );
        assert_eq!(lib.folders[1].cost_usd(), None);
    }

    #[test]
    fn config_dir_must_hold_sessions() {
        let fx = fixture();
        assert_eq!(config_dirs(vec![fx.0.clone()]), Ok(vec![fx.0.clone()]));
        let err = config_dirs(vec![fx.0.clone(), fx.0.join("nope")]).unwrap_err();
        assert!(err.contains("no Claude Code sessions"), "{err}");
    }

    #[test]
    fn two_profiles_share_a_folder() {
        let fx = fixture();
        let other = fx.0.with_extension("profile2");
        let _ = std::fs::remove_dir_all(&other);
        let shop = other.join("projects/-work-shop");
        std::fs::create_dir_all(&shop).unwrap();
        std::fs::copy(
            fx.0.join("projects/-work-shop/aaaa-1111.jsonl"),
            shop.join("eeee-5555.jsonl"),
        )
        .unwrap();

        let lib = load(&[fx.0.clone(), other.clone()]).unwrap();
        assert_eq!(lib.folders.len(), 2);
        let shop = lib.folders.iter().find(|f| f.path == "/work/shop").unwrap();
        assert_eq!(shop.sessions.len(), 3);
        let profiles: Vec<_> = shop.sessions.iter().filter_map(profile_of).collect();
        assert!(profiles.contains(&other.as_path()) && profiles.contains(&fx.0.as_path()));
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn periods_count_back_from_now() {
        let now: DateTime<Utc> = "2026-03-05T09:00:10Z".parse().unwrap();
        assert_eq!(Period::All.since(now, &Utc), None);
        assert_eq!(
            Period::Today.since(now, &Utc).unwrap().to_rfc3339(),
            "2026-03-05T00:00:00+00:00"
        );
        assert_eq!(
            Period::Week.since(now, &Utc).unwrap().to_rfc3339(),
            "2026-02-26T09:00:10+00:00"
        );
        assert_eq!(Period::Year.next(), Period::All);

        let fx = fixture();
        let lib = load(std::slice::from_ref(&fx.0)).unwrap();
        let week = active_since(&lib.folders, Period::Week.since(now, &Utc));
        assert_eq!(week.len(), 1);
        assert_eq!(week[0].path, "/work/shop");
        assert_eq!(week[0].sessions.len(), 2);
        assert_eq!(active_since(&lib.folders, None).len(), 2);
    }
}
