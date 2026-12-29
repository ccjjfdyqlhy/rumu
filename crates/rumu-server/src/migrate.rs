//! One-time `RUMU_HOME` layout and config migrations, kept separate from the
//! runtime subsystems so core code only ever deals with the current layout.
//!
//! [`run`] executes once at startup under the home lock, before `Store`,
//! `Blobs`, `Workspaces`, `Decks` or `Settings` open their files.

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::path::Path;

use anyhow::{Context, Result, bail};
use rumu_core::PluginSettings;
use rumu_plugins::WorkspaceInput;
use serde::Deserialize;
use tracing::info;

use crate::{auth, boot, settings};

const LEGACY_LOCK_FILE: &str = "lock";
const LEGACY_CONFIG_FILE: &str = "config.yaml";
const LEGACY_WORKSPACES_FILE: &str = "workspaces.yaml";

/// Ensure no older binary is holding the legacy top-level `<home>/lock`, then
/// remove it once the caller already holds `state/lock`.
pub(crate) fn probe_legacy_lock(home: &Path) -> Result<()> {
    let legacy = home.join(LEGACY_LOCK_FILE);
    if !legacy.exists() {
        return Ok(());
    }
    let old = File::options()
        .write(true)
        .open(&legacy)
        .with_context(|| format!("opening {}", legacy.display()))?;
    match old.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!(
            "another rumu process is using RUMU_HOME at {}; stop it or point RUMU_HOME elsewhere",
            home.display()
        ),
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", legacy.display()));
        }
    }
    drop(old);
    let _ = fs::remove_file(&legacy);
    Ok(())
}

/// Upgrade a legacy `RUMU_HOME` in place. Idempotent when run on an already
/// migrated or fresh home.
pub(crate) fn run(home: &Path) -> Result<()> {
    let state = home.join("state");
    fs::create_dir_all(&state).with_context(|| format!("creating {}", state.display()))?;

    move_state_files(home)?;
    move_plugin_data(home)?;
    migrate_blobs(home)?;
    migrate_config_yaml(home)?;
    migrate_workspaces_yaml(home)?;
    clean_obsolete(home);
    Ok(())
}

/// Move top-level machine/runtime files into `state/`.
fn move_state_files(home: &Path) -> Result<()> {
    for (old, new) in [
        ("token", auth::TOKEN_FILE),
        ("default-assistant", rumu_cards::DEFAULT_FILE),
        ("grants.json", rumu_cards::GRANTS_FILE),
        ("seen.json", boot::SEEN_FILE),
        ("projects.yaml", rumu_plugins::PROJECTS_FILE),
    ] {
        let src = home.join(old);
        if !src.is_file() {
            continue;
        }
        let dst = home.join(new);
        if dst.exists() {
            let _ = fs::remove_file(&src);
        } else {
            fs::rename(&src, &dst)
                .with_context(|| format!("moving {} to {}", src.display(), dst.display()))?;
        }
    }
    Ok(())
}

/// Move `plugin-data/<name>` directories into `state/plugins/<name>`.
fn move_plugin_data(home: &Path) -> Result<()> {
    let old_dir = home.join("plugin-data");
    if !old_dir.is_dir() {
        return Ok(());
    }
    let dst_root = home.join(rumu_plugins::install::PLUGIN_DATA_DIR);
    fs::create_dir_all(&dst_root).with_context(|| format!("creating {}", dst_root.display()))?;
    if let Ok(entries) = fs::read_dir(&old_dir) {
        for entry in entries.flatten() {
            let src = entry.path();
            let dst = dst_root.join(entry.file_name());
            if !dst.exists() {
                fs::rename(&src, &dst)
                    .with_context(|| format!("moving {} to {}", src.display(), dst.display()))?;
            }
        }
    }
    let _ = fs::remove_dir(&old_dir);
    Ok(())
}

/// Shard flat `blobs/<sha256>` into `blobs/<2hex>/<sha256>` and relocate
/// derived `blobs/model/<sha256>` copies into `cache/blobs/<2hex>/<sha256>`.
fn migrate_blobs(home: &Path) -> Result<()> {
    let blobs_dir = home.join("blobs");
    if !blobs_dir.is_dir() {
        return Ok(());
    }
    let moved = shard_flat_hashes(&blobs_dir, &blobs_dir)
        .with_context(|| format!("sharding {}", blobs_dir.display()))?;
    if moved > 0 {
        info!(moved, "sharded flat blobs directory");
    }

    let old_model = blobs_dir.join("model");
    if old_model.is_dir() {
        let cache_blobs = home.join("cache/blobs");
        fs::create_dir_all(&cache_blobs)
            .with_context(|| format!("creating {}", cache_blobs.display()))?;
        shard_flat_hashes(&old_model, &cache_blobs).with_context(|| {
            format!(
                "moving {} to {}",
                old_model.display(),
                cache_blobs.display()
            )
        })?;
        let _ = fs::remove_dir(&old_model);
    }
    Ok(())
}

fn shard_flat_hashes(src_dir: &Path, dst_root: &Path) -> std::io::Result<usize> {
    let entries = match fs::read_dir(src_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let src = entry.path();
        if rumu_blob::is_hash(name_str) {
            let bucket = dst_root.join(&name_str[..2]);
            fs::create_dir_all(&bucket)?;
            let dst = bucket.join(name_str);
            if dst.exists() {
                fs::remove_file(&src)?;
            } else {
                fs::rename(&src, &dst)?;
            }
            moved += 1;
        } else if src_dir != dst_root && name_str.starts_with('.') && name_str.ends_with(".tmp") {
            let _ = fs::remove_file(&src);
        }
    }
    Ok(moved)
}

/// Move `plugins:` from legacy `config.yaml` into `settings.yaml` and delete
/// `config.yaml`. An unparseable `config.yaml` aborts startup so configured
/// plugins are never lost silently.
fn migrate_config_yaml(home: &Path) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OldConfig {
        #[serde(default)]
        plugins: Vec<OldPlugin>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OldPlugin {
        name: Option<String>,
        #[serde(default)]
        cmd: Vec<String>,
        cwd: Option<String>,
    }

    let old_path = home.join(LEGACY_CONFIG_FILE);
    let text = match fs::read_to_string(&old_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", old_path.display())),
    };
    let old_plugins = rumu_cards::yaml::from_str::<Option<OldConfig>>(&text)
        .with_context(|| format!("parsing {}", old_path.display()))?
        .map_or_else(Vec::new, |o| o.plugins);

    if !old_plugins.is_empty() {
        let settings_path = home.join(settings::SETTINGS_FILE);
        let mut file: settings::File = match fs::read_to_string(&settings_path) {
            Ok(s) => rumu_cards::yaml::from_str::<Option<settings::File>>(&s)
                .with_context(|| format!("parsing {}", settings_path.display()))?
                .unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => settings::File::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", settings_path.display()));
            }
        };
        for (i, p) in old_plugins.into_iter().enumerate() {
            let name = p.name.unwrap_or_else(|| match p.cmd.first() {
                Some(program) => Path::new(program)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| program.clone()),
                None => format!("plugin-{}", i + 1),
            });
            let name: String = name
                .chars()
                .map(|c| match c {
                    'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '-' => c,
                    _ => '-',
                })
                .take(64)
                .collect();
            file.plugins.entry(name).or_insert(PluginSettings {
                command: p.cmd,
                cwd: p.cwd,
                ..Default::default()
            });
        }
        settings::save(&settings_path, &file)?;
    }

    fs::remove_file(&old_path).with_context(|| format!("removing {}", old_path.display()))?;
    info!("moved config.yaml's plugins into settings.yaml");
    Ok(())
}

/// Expand legacy name-list entries in `state/projects.yaml` from a legacy
/// `workspaces.yaml`, rewrite `state/projects.yaml` inline, and remove
/// `workspaces.yaml`.
fn migrate_workspaces_yaml(home: &Path) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum LegacyRegistryEntry {
        Path(String),
        Map {
            root: String,
            #[serde(default)]
            ssh: Option<String>,
            #[serde(default)]
            read_only: bool,
        },
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredEntry {
        LegacyName(String),
        Inline(WorkspaceInput),
    }

    let projects_path = home.join(rumu_plugins::PROJECTS_FILE);
    let legacy_ws_path = home.join(LEGACY_WORKSPACES_FILE);

    if projects_path.is_file() {
        let text = fs::read_to_string(&projects_path)
            .with_context(|| format!("reading {}", projects_path.display()))?;
        let raw: Option<BTreeMap<String, Vec<StoredEntry>>> = rumu_cards::yaml::from_str(&text)
            .with_context(|| format!("parsing {}", projects_path.display()))?;
        let raw = raw.unwrap_or_default();
        let has_legacy = raw
            .values()
            .flatten()
            .any(|e| matches!(e, StoredEntry::LegacyName(_)));

        if has_legacy {
            let registry: BTreeMap<String, WorkspaceInput> = if legacy_ws_path.is_file() {
                let ws_text = fs::read_to_string(&legacy_ws_path)
                    .with_context(|| format!("reading {}", legacy_ws_path.display()))?;
                let entries: Option<BTreeMap<String, LegacyRegistryEntry>> =
                    rumu_cards::yaml::from_str(&ws_text)
                        .with_context(|| format!("parsing {}", legacy_ws_path.display()))?;
                entries
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name, entry)| {
                        let (root, ssh, read_only) = match entry {
                            LegacyRegistryEntry::Path(root) => (root, None, false),
                            LegacyRegistryEntry::Map {
                                root,
                                ssh,
                                read_only,
                            } => (root, ssh, read_only),
                        };
                        (
                            name.clone(),
                            WorkspaceInput {
                                name: Some(name),
                                root,
                                ssh,
                                read_only,
                            },
                        )
                    })
                    .collect()
            } else {
                BTreeMap::new()
            };

            let mut out: BTreeMap<String, Vec<WorkspaceInput>> = BTreeMap::new();
            for (project_id, items) in raw {
                let mut inlined = Vec::new();
                for item in items {
                    match item {
                        StoredEntry::LegacyName(name) => {
                            if let Some(ws) = registry.get(&name) {
                                inlined.push(ws.clone());
                            }
                        }
                        StoredEntry::Inline(inp) => inlined.push(inp),
                    }
                }
                let resolved = rumu_plugins::resolve_project_workspaces(inlined)
                    .with_context(|| format!("migrating workspaces for project {project_id}"))?;
                if !resolved.is_empty() {
                    out.insert(
                        project_id,
                        resolved.into_iter().map(WorkspaceInput::from).collect(),
                    );
                }
            }
            let out_text = serde_saphyr::to_string(&out)
                .with_context(|| format!("serializing {}", projects_path.display()))?;
            let tmp = projects_path.with_extension("yaml.tmp");
            fs::write(&tmp, out_text).with_context(|| format!("writing {}", tmp.display()))?;
            fs::rename(&tmp, &projects_path)
                .with_context(|| format!("renaming {}", tmp.display()))?;
        }
    }

    if legacy_ws_path.is_file() {
        let _ = fs::remove_file(&legacy_ws_path);
    }
    Ok(())
}

/// Delete dead remnants left behind by earlier versions.
fn clean_obsolete(home: &Path) {
    for file in ["rumu.db", "config.yaml.migrated"] {
        let p = home.join(file);
        if p.is_file() {
            let _ = fs::remove_file(&p);
        }
    }
    let old_bin = home.join("cache/bin");
    if old_bin.is_dir() {
        let _ = fs::remove_dir_all(&old_bin);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rumu_core::Titles;
    use rumu_llm::GenaiLlm;
    use rumu_plugins::McpHub;

    use super::*;

    #[test]
    fn migrates_legacy_home_layout_and_cleans_obsolete_files() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        fs::write(home.join("token"), "a".repeat(64)).unwrap();
        fs::write(home.join("default-assistant"), "assist-1\n").unwrap();
        fs::write(home.join("grants.json"), "{}\n").unwrap();
        fs::write(home.join("seen.json"), "{\"s1\":100}\n").unwrap();
        fs::write(
            home.join("workspaces.yaml"),
            "app:\n  ssh: deploy@prod\n  root: /srv/app\n  read_only: true\nproj: /tmp/proj\n",
        )
        .unwrap();
        fs::write(
            home.join("projects.yaml"),
            "p1:\n  - proj\n  - app\n  - ghost\n",
        )
        .unwrap();
        fs::create_dir_all(home.join("plugin-data/demo")).unwrap();
        fs::write(home.join("plugin-data/demo/db.json"), "1").unwrap();

        let h1 = rumu_blob::hash_of(b"orig");
        let h2 = rumu_blob::hash_of(b"scaled");
        fs::create_dir_all(home.join("blobs/model")).unwrap();
        fs::write(home.join("blobs").join(&h1), b"orig").unwrap();
        fs::write(home.join("blobs/model").join(&h2), b"scaled").unwrap();
        fs::write(home.join("blobs/model/.partial.1.0.tmp"), b"x").unwrap();

        fs::write(home.join("rumu.db"), b"").unwrap();
        fs::write(home.join("config.yaml.migrated"), b"old").unwrap();
        fs::create_dir_all(home.join("cache/bin")).unwrap();
        fs::write(home.join("cache/bin/rumu"), b"").unwrap();

        run(home).unwrap();
        // Idempotent on a second run.
        run(home).unwrap();

        assert_eq!(
            fs::read_to_string(home.join("state/token")).unwrap(),
            "a".repeat(64)
        );
        assert_eq!(
            fs::read_to_string(home.join("state/default-assistant")).unwrap(),
            "assist-1\n"
        );
        assert_eq!(
            fs::read_to_string(home.join("state/grants.json")).unwrap(),
            "{}\n"
        );
        assert_eq!(
            fs::read_to_string(home.join("state/seen.json")).unwrap(),
            "{\"s1\":100}\n"
        );
        assert_eq!(
            fs::read_to_string(home.join("state/plugins/demo/db.json")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read(home.join("blobs").join(&h1[..2]).join(&h1)).unwrap(),
            b"orig"
        );
        assert_eq!(
            fs::read(home.join("cache/blobs").join(&h2[..2]).join(&h2)).unwrap(),
            b"scaled"
        );

        let registry = rumu_plugins::load_workspaces(home).unwrap();
        let list = registry.project("p1");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "proj");
        assert_eq!(list[0].root.as_str(), "/tmp/proj");
        assert_eq!(list[1].name, "app");
        assert_eq!(list[1].ssh.as_deref(), Some("deploy@prod"));
        assert!(list[1].read_only);

        for gone in [
            "token",
            "default-assistant",
            "grants.json",
            "seen.json",
            "projects.yaml",
            "workspaces.yaml",
            "plugin-data",
            "blobs/model",
            "rumu.db",
            "config.yaml.migrated",
            "cache/bin",
        ] {
            assert!(!home.join(gone).exists(), "{gone} should be gone");
        }
    }

    #[test]
    fn migrates_config_yaml_plugins_into_settings_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::write(
            home.join("settings.yaml"),
            "titles: first\nplugins:\n  kept: { command: [kept] }\n",
        )
        .unwrap();
        let old = "# rumu configuration\n\
                   plugins:\n\
                   \x20 - name: scratch-path\n\
                   \x20   cmd: [python3, plugins/scratch-path.py]\n\
                   \x20 - cmd: [/opt/tools/lint.py]\n\
                   \x20   cwd: tools\n\
                   \x20 - name: kept\n\
                   \x20   cmd: [other]\n";
        fs::write(home.join("config.yaml"), old).unwrap();

        run(home).unwrap();
        assert!(!home.join("config.yaml").exists());
        assert!(!home.join("config.yaml.migrated").exists());

        let llm = Arc::new(GenaiLlm::default());
        let s = settings::Settings::load(home, llm.clone(), McpHub::new(home)).unwrap();
        assert_eq!(s.info().titles, Titles::First);
        let info_plugins = rumu_cards::yaml::from_str::<settings::File>(
            &fs::read_to_string(home.join("settings.yaml")).unwrap(),
        )
        .unwrap()
        .plugins;
        assert_eq!(
            info_plugins.keys().collect::<Vec<_>>(),
            ["kept", "lint-py", "scratch-path"]
        );
        assert_eq!(
            info_plugins["scratch-path"].command.join(" "),
            "python3 plugins/scratch-path.py"
        );
        assert_eq!(info_plugins["kept"].command.join(" "), "kept");
        assert_eq!(info_plugins["lint-py"].cwd.as_deref(), Some("tools"));

        // An invalid config.yaml aborts migration without deleting it.
        fs::write(home.join("config.yaml"), "plugins: [").unwrap();
        assert!(run(home).is_err());
        assert!(home.join("config.yaml").exists());
    }

    #[test]
    fn probes_legacy_top_level_lock() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let old = File::create(home.join("lock")).unwrap();
        old.try_lock().unwrap();

        assert!(probe_legacy_lock(home).is_err());
        drop(old);

        probe_legacy_lock(home).unwrap();
        assert!(!home.join("lock").exists());
    }
}
