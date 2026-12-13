//! Oh My Pi 19.x: keep a typed MCP entry as the launch contract, but use one
//! user extension rather than OMP's discoverable (bash-command) MCP transport.
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{atomic_write_text, ensure_backup};

pub(super) const ID: &str = "oh-my-pi";
const MARKER: &str = "// Managed by fastsh: Oh My Pi tools v1 sha256:";
const INSTALLATION: &str = "const installation = ";

#[derive(Deserialize, Serialize)]
struct Installation {
    server: Value,
    created_server: bool,
    created_map: bool,
    created_list: bool,
}

pub(super) enum Change {
    Applied,
    Preserved(&'static str),
}

pub(super) fn extension(config: &Path) -> PathBuf {
    config.with_file_name("extensions").join("fastsh-tools.ts")
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() => fs::read_to_string(path)
            .map(Some)
            .map_err(|e| format!("reading {}: {e}", path.display())),
        Ok(_) => Err(format!("not a regular file: {}", path.display())),
        Err(e) => Err(format!("checking {}: {e}", path.display())),
    }
}

// A marker alone must not grant ownership of a hand-edited module. The checksum
// includes the exact launch arguments and which fields to undo on uninstall.
fn digest(body: &str) -> Result<String, String> {
    crate::hash_ops::sha256_bytes(body.as_bytes()).map_err(|e| e.to_string())
}

fn managed(text: &str) -> Option<Installation> {
    let (marker, body) = text.split_once('\n')?;
    if marker.strip_prefix(MARKER)? != digest(body).ok()? {
        return None;
    }
    let saved = body.lines().next()?.strip_prefix(INSTALLATION)?.strip_suffix(';')?;
    serde_json::from_str(saved).ok()
}

fn module(state: &Installation) -> Result<String, String> {
    // Use the MCP router's actual schemas, without starting a server at install
    // or extension-discovery time (or maintaining a second list of options).
    let tools = crate::FastshMcp::tool_router().list_all();
    let tools = serde_json::to_string(&tools).map_err(|e| e.to_string())?;
    let saved = serde_json::to_string(state).map_err(|e| e.to_string())?;
    let body = format!(
        "{INSTALLATION}{saved};\nconst tools = {tools};\n{}",
        include_str!("omp_tools.ts")
    );
    Ok(format!("{MARKER}{}\n{body}", digest(&body)?))
}

fn config_object(raw: Option<&str>) -> Result<Value, String> {
    // OMP reads the override lists with JSON.parse, not a JSONC parser. Never
    // silently discard comments or install only half of the integration.
    let value: Value = match raw {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(s)
            .map_err(|e| format!("OMP needs a valid JSON mcp.json: {e}"))?,
        _ => json!({}),
    };
    if !value.is_object() || value.get("mcpServers").is_some_and(|v| !v.is_object()) {
        return Err("expected an OMP object with an optional mcpServers object".into());
    }
    for key in ["disabledServers", "enabledServers"] {
        if let Some(list) = value.get(key) {
            if !list.as_array().is_some_and(|xs| xs.iter().all(Value::is_string)) {
                return Err(format!("expected an array of strings in {key}"));
            }
        }
    }
    Ok(value)
}

fn listed(config: &Value, key: &str) -> bool {
    config[key].as_array().is_some_and(|xs| xs.iter().any(|v| v == "fastsh"))
}

impl Installation {
    fn matches(&self, config: &Value) -> bool {
        config["mcpServers"]["fastsh"] == self.server
            && listed(config, "disabledServers")
            && !listed(config, "enabledServers")
    }
}

pub(super) fn configured(path: &Path, raw: &str) -> bool {
    let Ok(config) = config_object(Some(raw)) else {
        return false;
    };
    if !listed(&config, "disabledServers") {
        return config["mcpServers"]["fastsh"].is_object()
            && config["mcpServers"]["fastsh"]["enabled"] != false;
    }
    read(&extension(path))
        .ok()
        .flatten()
        .and_then(|s| managed(&s))
        .is_some_and(|state| state.matches(&config))
}

fn check_unchanged(path: &Path, previous: Option<&str>) -> Result<(), String> {
    if read(path)?.as_deref() != previous {
        return Err(format!("{} changed during installation; retry", path.display()));
    }
    Ok(())
}

fn save_config(path: &Path, before: Option<&str>, config: &Value) -> Result<(), String> {
    let formatted = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    check_unchanged(path, before)?;
    ensure_backup(path)?;
    atomic_write_text(path, &format!("{formatted}\n"))
}

pub(super) fn install(
    path: &Path,
    command: &Path,
    args: &[String],
    dry_run: bool,
) -> Result<Change, String> {
    let file = extension(path);
    for other in ["js", "mjs", "mts", "cjs", "cts", ""] {
        if file.with_extension(other).try_exists().map_err(|e| e.to_string())? {
            return Ok(Change::Preserved("another fastsh-tools extension exists"));
        }
    }
    let old_module = read(&file)?;
    let old_config = read(path)?;
    let mut config = config_object(old_config.as_deref())?;
    let current = config["mcpServers"].get("fastsh");
    if !command.is_absolute() {
        return Err("OMP requires an absolute fastsh executable path".into());
    }
    let command = command.to_str().ok_or("OMP requires a Unicode fastsh path")?;
    let mut server = json!({"type": "stdio", "command": command, "args": args, "enabled": true});
    // A plain reinstall must never silently lift a previously installed --root.
    if args.len() == 1 {
        if let Some([sub, flag, root]) = current.and_then(|v| v["args"].as_array()).map(Vec::as_slice) {
            if sub == "mcp" && flag == "--root" && root.as_str().is_some_and(|s| Path::new(s).is_absolute()) {
                server["args"] = json!([sub, flag, root]);
            }
        }
    }
    let state = if let Some(text) = &old_module {
        let Some(mut saved) = managed(text) else {
            return Ok(Change::Preserved("user-owned or edited fastsh-tools.ts"));
        };
        if !saved.matches(&config) || (!saved.created_server && saved.server != server) {
            return Ok(Change::Preserved("fastsh MCP entry or enable/disable policy changed"));
        }
        saved.server = server;
        saved
    } else {
        if listed(&config, "disabledServers") || listed(&config, "enabledServers") {
            return Ok(Change::Preserved("existing fastsh enable/disable override"));
        }
        // Migrate the old installer's exact typed stdio shape. Do not take
        // ownership of it or overwrite a custom command, env, tools or policy.
        if current.is_some_and(|v| *v != server) {
            return Ok(Change::Preserved("custom or disabled fastsh MCP entry"));
        }
        Installation {
            server,
            created_server: current.is_none(),
            created_map: config.get("mcpServers").is_none(),
            created_list: config.get("disabledServers").is_none(),
        }
    };
    if dry_run {
        return Ok(Change::Applied);
    }
    let new_module = module(&state)?;
    let config_changed = !state.matches(&config);
    if config_changed {
        config["mcpServers"]["fastsh"] = state.server;
        if !listed(&config, "disabledServers") {
            let list = config.as_object_mut().unwrap().entry("disabledServers").or_insert_with(|| json!([]));
            list.as_array_mut().unwrap().push(json!("fastsh"));
        }
    }
    // The extension remains inert unless both files agree. Publish it first;
    // if the JSON write fails, restore only our still-unchanged module.
    if old_module.as_deref() != Some(new_module.as_str()) {
        check_unchanged(&file, old_module.as_deref())?;
        atomic_write_text(&file, &new_module)?;
    }
    if config_changed {
        if let Err(e) = save_config(path, old_config.as_deref(), &config) {
            check_unchanged(&file, Some(&new_module))?;
            match old_module {
                Some(previous) => atomic_write_text(&file, &previous)?,
                None => fs::remove_file(&file).map_err(|err| err.to_string())?,
            }
            return Err(e);
        }
    }
    Ok(Change::Applied)
}

pub(super) fn uninstall(path: &Path, dry_run: bool) -> Result<Change, String> {
    let file = extension(path);
    let Some(text) = read(&file)? else {
        return Ok(Change::Preserved("no managed fastsh-tools.ts"));
    };
    let Some(state) = managed(&text) else {
        return Ok(Change::Preserved("user-owned or edited fastsh-tools.ts"));
    };
    let raw = read(path)?;
    let mut config = config_object(raw.as_deref())?;
    if state.matches(&config) {
        if state.created_server {
            let servers = config["mcpServers"].as_object_mut().unwrap();
            servers.remove("fastsh");
            if state.created_map && servers.is_empty() {
                config.as_object_mut().unwrap().remove("mcpServers");
            }
        }
        let disabled = config["disabledServers"].as_array_mut().unwrap();
        // Remove one entry, not an entire list or a second user-added disable.
        if let Some(i) = disabled.iter().rposition(|v| v == "fastsh") {
            disabled.remove(i);
        }
        if state.created_list && disabled.is_empty() {
            config.as_object_mut().unwrap().remove("disabledServers");
        }
        if !dry_run {
            check_unchanged(&file, Some(&text))?;
            save_config(path, raw.as_deref(), &config)?;
        }
    }
    // If the user changed the entry or its policy, keep both. A failed
    // extension cleanup after removing the config cannot launch a child.
    if !dry_run {
        check_unchanged(&file, Some(&text))?;
        fs::remove_file(&file).map_err(|e| e.to_string())?;
    }
    Ok(Change::Applied)
}
