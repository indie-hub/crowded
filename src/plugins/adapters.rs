//! Vendor-adapter lifecycle for an installed plugin: planning, enabling and
//! disabling hooks/OpenCode links, and the persisted `.crowded-adapters.json`
//! state that tracks what Crowded manages so it can be rolled back cleanly.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(windows)]
use std::os::windows::fs::symlink_file as symlink;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::toolbox::{
    HookMatch, HookOwners, has_owner_prefix, managed_hook_position, remove_empty_directory,
    strip_owned_hook_commands,
};

use super::{
    INSTALLS_DIRECTORY, NativeHooks, NativePluginManifest, invalid_data, invalid_input,
    load_record, validate_name,
};

pub(super) const ADAPTER_FILE: &str = ".crowded-adapters.json";
const ADAPTER_VERSION: u32 = 1;

#[derive(Deserialize)]
struct MarketplaceManifest {
    plugins: Vec<MarketplaceEntry>,
}

/// Claude spells `source` as a path string; Codex uses an object such as
/// `{"source": "local", "path": "./plugins/x"}`. Only the matching entry's
/// source is interpreted, so another plugin's shape cannot break planning.
#[derive(Deserialize)]
struct MarketplaceEntry {
    name: String,
    source: Value,
}

const CLAUDE_MARKETPLACE: &str = ".claude-plugin/marketplace.json";
const CODEX_MARKETPLACE: &str = ".agents/plugins/marketplace.json";

#[derive(Deserialize, Serialize)]
pub(super) struct AdapterState {
    version: u32,
    pub(super) links: Vec<AdapterLink>,
    pub(super) hooks: Vec<AdapterHooks>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct AdapterLink {
    path: PathBuf,
    target: PathBuf,
    #[serde(default)]
    copied: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct AdapterHooks {
    path: PathBuf,
    entries: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    created: bool,
    /// The plugin root used when the managed commands were written. v2 hooks
    /// carry the marketplace-selected subdirectory, not the install root, and
    /// disable must reconstruct the same ownership prefix to remove them.
    #[serde(default)]
    plugin_root: Option<PathBuf>,
}

struct HookUpdate {
    managed: AdapterHooks,
    original: Option<String>,
    generated: Option<String>,
}

pub(super) fn preview_adapters(root: &Path, name: &str) -> io::Result<()> {
    let plan = adapter_plan(root, name)?;
    if plan.hooks.is_empty() && plan.links.is_empty() {
        println!("{name} has no supported vendor adapters");
        return Ok(());
    }
    for hooks in &plan.hooks {
        let count: usize = hooks.entries.values().map(Vec::len).sum();
        println!("hooks  {} ({count} handler(s))", hooks.path.display());
        for command in hook_commands(&hooks.entries) {
            println!("       {command}");
        }
    }
    for link in &plan.links {
        println!(
            "link   {} -> {}",
            link.path.display(),
            link.target.display()
        );
    }
    Ok(())
}

pub(super) fn enable_adapters(root: &Path, name: &str) -> io::Result<AdapterState> {
    validate_name("plugin", name)?;
    let installed = root.join(INSTALLS_DIRECTORY).join(name);
    let state_path = installed.join(ADAPTER_FILE);
    if state_path.try_exists()? {
        return Err(invalid_input(format!(
            "plugin `{name}` vendor adapters are already enabled"
        )));
    }

    let mut plan = adapter_plan(root, name)?;
    if plan.hooks.is_empty() && plan.links.is_empty() {
        return Err(invalid_input(format!(
            "plugin `{name}` has no supported vendor adapters"
        )));
    }
    for link in &plan.links {
        let path = root.join(&link.path);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(invalid_input(format!(
                    "{} already exists; refusing to replace it",
                    path.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let updates = plan
        .hooks
        .iter()
        .map(|hooks| prepare_hook_enable(root, hooks))
        .collect::<io::Result<Vec<_>>>()?;

    fs::create_dir_all(root.join(".crowded/plugin-data").join(name))?;
    let mut created_links = Vec::new();
    for link in &mut plan.links {
        let path = root.join(&link.path);
        let result = path
            .parent()
            .ok_or_else(|| invalid_input("adapter link has no parent"))
            .and_then(fs::create_dir_all)
            .and_then(|()| create_adapter_link(&path, &link.target));
        match result {
            Ok(copied) => link.copied = copied,
            Err(error) => {
                rollback_links(root, &created_links);
                return Err(error);
            }
        }
        created_links.push(link.clone());
    }

    for (applied, update) in updates.iter().enumerate() {
        if let Err(error) = apply_hook_update(root, update) {
            rollback_hooks(root, &updates[..applied]);
            rollback_links(root, &created_links);
            return Err(error);
        }
    }

    let state = AdapterState {
        version: ADAPTER_VERSION,
        links: plan.links,
        hooks: updates
            .iter()
            .map(|update| update.managed.clone())
            .collect(),
    };
    let contents = match serde_json::to_string_pretty(&state) {
        Ok(contents) => contents + "\n",
        Err(error) => {
            rollback_hooks(root, &updates);
            rollback_links(root, &created_links);
            return Err(io::Error::other(error));
        }
    };
    if let Err(error) = write_text_atomic(&state_path, &contents) {
        rollback_hooks(root, &updates);
        rollback_links(root, &created_links);
        return Err(error);
    }
    Ok(state)
}

pub(super) fn disable_adapters(root: &Path, name: &str) -> io::Result<AdapterState> {
    validate_name("plugin", name)?;
    let installed = root.join(INSTALLS_DIRECTORY).join(name);
    let state_path = installed.join(ADAPTER_FILE);
    let state: AdapterState = serde_json::from_str(&fs::read_to_string(&state_path)?)
        .map_err(|error| invalid_data(format!("invalid {}: {error}", state_path.display())))?;
    if state.version != ADAPTER_VERSION {
        return Err(invalid_data(format!(
            "{} uses unsupported adapter state version {}",
            state_path.display(),
            state.version
        )));
    }

    for link in &state.links {
        let path = root.join(&link.path);
        if link.copied {
            match fs::read(&path) {
                Ok(contents) if contents == fs::read(adapter_source(&path, &link.target)?)? => {}
                Ok(_) => {
                    return Err(invalid_data(format!(
                        "{} no longer matches the Crowded-managed adapter",
                        path.display()
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            continue;
        }
        match fs::read_link(&path) {
            Ok(target) if target == link.target => {}
            Ok(_) => {
                return Err(invalid_data(format!(
                    "{} no longer points to the Crowded-managed adapter",
                    path.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let updates = state
        .hooks
        .iter()
        .map(|hooks| prepare_hook_disable(root, name, hooks))
        .collect::<io::Result<Vec<_>>>()?;

    for (applied, update) in updates.iter().enumerate() {
        if let Err(error) = apply_hook_update(root, update) {
            rollback_hooks(root, &updates[..applied]);
            return Err(error);
        }
    }
    let mut removed_links = Vec::new();
    for link in &state.links {
        let path = root.join(&link.path);
        match fs::remove_file(&path) {
            Ok(()) => removed_links.push(link.clone()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                rollback_hooks(root, &updates);
                restore_links(root, &removed_links);
                return Err(error);
            }
        }
    }
    if let Err(error) = fs::remove_file(&state_path) {
        rollback_hooks(root, &updates);
        restore_links(root, &removed_links);
        return Err(error);
    }
    remove_empty_directory(&root.join(".opencode/plugins"))?;
    remove_empty_directory(&root.join(".opencode/command"))?;
    Ok(state)
}

/// OpenCode plugin files in the project that currently link to this plugin's
/// adapters. A state entry whose project file is gone or changed does not count.
pub(super) fn loaded_opencode_files(root: &Path, name: &str) -> io::Result<Vec<PathBuf>> {
    let installed = root.join(INSTALLS_DIRECTORY).join(name);
    let state_path = installed.join(ADAPTER_FILE);
    let state: AdapterState = match fs::read_to_string(&state_path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| invalid_data(format!("invalid {}: {error}", state_path.display())))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if state.version != ADAPTER_VERSION {
        return Ok(Vec::new());
    }
    let mut present = Vec::new();
    for link in &state.links {
        if link.path.parent() != Some(Path::new(".opencode/plugins")) {
            continue;
        }
        let path = root.join(&link.path);
        let linked = if link.copied {
            match (
                fs::read(&path),
                fs::read(adapter_source(&path, &link.target)?),
            ) {
                (Ok(current), Ok(source)) => current == source,
                _ => false,
            }
        } else {
            // `read_link` succeeds for a dangling link; OpenCode cannot load a
            // target that no longer exists, so the link is missing.
            fs::read_link(&path).is_ok_and(|target| target == link.target) && path.exists()
        };
        if linked {
            present.push(link.path.clone());
        }
    }
    present.sort();
    Ok(present)
}

pub(super) fn adapter_plan(root: &Path, name: &str) -> io::Result<AdapterState> {
    validate_name("plugin", name)?;
    let installed = root.join(INSTALLS_DIRECTORY).join(name);
    if fs::symlink_metadata(&installed)?.file_type().is_symlink() {
        return Err(invalid_data(format!(
            "{} must not be a symbolic link",
            installed.display()
        )));
    }
    let record = load_record(&installed)?;
    if record.name != name {
        return Err(invalid_data(format!(
            "{} belongs to plugin `{}`",
            installed.display(),
            record.name
        )));
    }

    let mut hooks = Vec::new();
    let mut claude_source: Option<PathBuf> = None;
    for (manifest_path, target, conventional_hooks) in [
        (
            ".claude-plugin/plugin.json",
            PathBuf::from(".claude/settings.local.json"),
            Some("hooks/hooks.json"),
        ),
        (
            ".codex-plugin/plugin.json",
            PathBuf::from(".codex/hooks.json"),
            None,
        ),
    ] {
        let is_codex = target == Path::new(".codex/hooks.json");
        let root_manifest = if installed.join(manifest_path).try_exists()? {
            let path = safe_plugin_file(&installed, manifest_path)?;
            let manifest = read_native_manifest(&path)?;
            if manifest.name != name {
                return Err(invalid_data(format!(
                    "{} belongs to plugin `{}`",
                    path.display(),
                    manifest.name
                )));
            }
            Some(manifest)
        } else {
            None
        };
        // v2 keeps stale manifests at the repo root and points to the real
        // plugin from a marketplace. Claude's root bundle is hookless, so its
        // marketplace is followed only then, and the Gemini hooks/hooks.json
        // fallback can never be installed as Claude hooks. Codex's root
        // manifest still declares hooks for scripts v2 no longer ships, so the
        // Codex marketplace wins whenever it exists. Without a marketplace the
        // root layout stays in use.
        let root_declares_hooks = root_manifest
            .as_ref()
            .is_some_and(|manifest| manifest.hooks.is_some());
        let selected_root = if is_codex {
            marketplace_plugin_root(&installed, name, CODEX_MARKETPLACE, root_declares_hooks)?
        } else if root_manifest
            .as_ref()
            .is_some_and(|manifest| manifest.hooks.is_none())
        {
            marketplace_plugin_root(&installed, name, CLAUDE_MARKETPLACE, root_declares_hooks)?
        } else {
            None
        };
        let plugin_root = selected_root.as_deref().unwrap_or(&installed);
        if selected_root.is_some() && !is_codex {
            claude_source = selected_root
                .as_deref()
                .and_then(|path| path.strip_prefix(&installed).ok())
                .map(Path::to_path_buf);
        }
        let manifest = match (&selected_root, root_manifest) {
            (Some(selected_root), _) => {
                let selected_path = safe_plugin_file(selected_root, manifest_path)?;
                let selected = read_native_manifest(&selected_path)?;
                if selected.name != name {
                    return Err(invalid_data(format!(
                        "{} belongs to plugin `{}`",
                        selected_path.display(),
                        selected.name
                    )));
                }
                if selected.hooks.is_none() {
                    return Err(invalid_data(format!(
                        "{} declares no hooks",
                        selected_path.display()
                    )));
                }
                selected
            }
            (None, Some(manifest)) => manifest,
            (None, None) => continue,
        };
        let hook_paths: Vec<&str> = match &manifest.hooks {
            Some(NativeHooks::Single(path)) => vec![path],
            Some(NativeHooks::Multiple(paths)) => paths.iter().map(String::as_str).collect(),
            None => conventional_hooks.into_iter().collect(),
        };
        let mut entries = BTreeMap::new();
        let mut found = false;
        for hook_path in hook_paths {
            if !plugin_root.join(hook_path).try_exists()? {
                continue;
            }
            let hook_path = safe_plugin_file(plugin_root, hook_path)?;
            found = true;
            for (event, handlers) in adapted_hooks(root, name, &hook_path, plugin_root, is_codex)? {
                entries
                    .entry(event)
                    .or_insert_with(Vec::new)
                    .extend(handlers);
            }
        }
        if found {
            hooks.push(AdapterHooks {
                path: target,
                entries,
                created: false,
                plugin_root: Some(plugin_root.to_path_buf()),
            });
        }
    }

    let mut links = Vec::new();
    collect_adapter_links(name, &installed, ".opencode/plugins", &mut links)?;
    collect_bundled_opencode_link(name, &installed, claude_source.as_deref(), &mut links)?;
    collect_adapter_links(name, &installed, ".opencode/command", &mut links)?;
    Ok(AdapterState {
        version: ADAPTER_VERSION,
        links,
        hooks,
    })
}

fn read_native_manifest(path: &Path) -> io::Result<NativePluginManifest> {
    serde_json::from_str(&fs::read_to_string(path)?)
        .map_err(|error| invalid_data(format!("invalid {}: {error}", path.display())))
}

fn plugin_relative(relative: &str) -> io::Result<PathBuf> {
    let relative = Path::new(relative.strip_prefix("./").unwrap_or(relative));
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid_data(
            "plugin adapter path must stay inside the plugin",
        ));
    }
    Ok(relative.to_path_buf())
}

/// A regular file inside the plugin. Every component is walked: a symlinked
/// parent can escape the plugin just as easily as a symlinked final file.
fn safe_plugin_file(installed: &Path, relative: &str) -> io::Result<PathBuf> {
    let relative = plugin_relative(relative)?;
    let mut path = installed.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(part) = components.next() {
        path.push(part);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(invalid_data(format!(
                "{} must not be a symbolic link",
                path.display()
            )));
        }
        if components.peek().is_some() && !metadata.is_dir() {
            return Err(invalid_data(format!(
                "{} must be a directory inside the plugin",
                path.display()
            )));
        }
        if components.peek().is_none() && !metadata.is_file() {
            return Err(invalid_data(format!(
                "{} must be a regular file",
                path.display()
            )));
        }
    }
    Ok(path)
}

/// A marketplace `source` is a directory inside the installed plugin. Walk every
/// component so a symlink in the middle cannot escape the plugin tree.
fn safe_plugin_dir(installed: &Path, relative: &str) -> io::Result<PathBuf> {
    let relative = plugin_relative(relative)?;
    let mut path = installed.to_path_buf();
    for part in relative.components() {
        path.push(part);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(invalid_data(format!(
                "{} must be a directory inside the plugin",
                path.display()
            )));
        }
    }
    Ok(path)
}

/// A marketplace URL and an install source name the same repository when they
/// differ only by one trailing slash and one trailing `.git`.
fn trimmed_repository(source: &str) -> &str {
    let trimmed = source.strip_suffix('/').unwrap_or(source);
    trimmed.strip_suffix(".git").unwrap_or(trimmed)
}

/// The plugin root a vendor marketplace (`.claude-plugin/marketplace.json` or
/// `.agents/plugins/marketplace.json`) declares. A missing marketplace means
/// "keep the old root layout"; a present one must name exactly one matching
/// plugin with a contained local source, or planning fails loudly. A URL source
/// naming the installed repository also keeps the root layout when that root
/// declares hooks.
fn marketplace_plugin_root(
    installed: &Path,
    name: &str,
    marketplace: &str,
    root_declares_hooks: bool,
) -> io::Result<Option<PathBuf>> {
    if !installed.join(marketplace).try_exists()? {
        return Ok(None);
    }
    let manifest_path = safe_plugin_file(installed, marketplace)?;
    let manifest: MarketplaceManifest = serde_json::from_str(&fs::read_to_string(&manifest_path)?)
        .map_err(|error| invalid_data(format!("invalid {}: {error}", manifest_path.display())))?;
    let mut sources = manifest
        .plugins
        .iter()
        .filter(|entry| entry.name == name)
        .map(|entry| &entry.source);
    let source = sources
        .next()
        .ok_or_else(|| invalid_data(format!("{name} has no matching marketplace entry")))?;
    if sources.next().is_some() {
        return Err(invalid_data(format!(
            "{name} has several matching marketplace entries"
        )));
    }
    let local = source
        .get("source")
        .is_none_or(|kind| kind.as_str() == Some("local"));
    let remote_url = source
        .get("source")
        .and_then(Value::as_str)
        .filter(|kind| *kind == "url")
        .and_then(|_| source.get("url").and_then(Value::as_str));
    let record_source = if root_declares_hooks && remote_url.is_some() {
        Some(load_record(installed)?.source)
    } else {
        None
    };
    let same_repository = record_source
        .as_deref()
        .zip(remote_url)
        .is_some_and(|(record, url)| trimmed_repository(url) == trimmed_repository(record));
    let path = match source {
        Value::String(path) => Some(path.as_str()),
        Value::Object(_) if local => source.get("path").and_then(Value::as_str),
        // A URL source naming the installed repo is stale metadata; ref is ignored because the pin decides the revision.
        Value::Object(_) if same_repository => return Ok(None),
        _ => None,
    }
    .ok_or_else(|| {
        invalid_data(format!(
            "{}: {name} needs a local source path",
            manifest_path.display()
        ))
    })?;
    safe_plugin_dir(installed, path).map(Some)
}

/// Events from another vendor's hook schema. Claude and Codex never emit these,
/// so seeing one means the wrong manifest was selected. Unknown events are
/// allowed: they may be legitimate additions in a future version.
const FOREIGN_ONLY_EVENTS: [&str; 7] = [
    "AfterTool",
    "BeforeAgent",
    "AfterAgent",
    "BeforeModel",
    "AfterModel",
    "BeforeTool",
    "PreCompress",
];

/// Vendor ids seen in shipped `--agent` flags. An unrecognised value is another
/// plugin's own syntax, not a vendor marker, and is deliberately left alone.
const KNOWN_AGENTS: [&str; 11] = [
    "claude-code",
    "claude",
    "codex",
    "gemini",
    "qwen",
    "copilot-cli",
    "vscode",
    "opencode",
    "pi",
    "kiro",
    "zcode",
];

fn foreign_agent(command: &str, is_codex: bool) -> Option<&str> {
    let mut parts = command.split_whitespace();
    while let Some(part) = parts.next() {
        let value = if let Some(value) = part.strip_prefix("--agent=") {
            value
        } else if part == "--agent" {
            parts.next()?
        } else {
            continue;
        };
        let value = value.trim_matches(|character| character == '"' || character == '\'');
        if KNOWN_AGENTS.contains(&value) {
            let own = if is_codex { "codex" } else { "claude-code" };
            if value != own && !(value == "claude" && !is_codex) {
                return Some(value);
            }
        }
    }
    None
}

fn adapted_hooks(
    root: &Path,
    name: &str,
    hook_path: &Path,
    plugin_root: &Path,
    is_codex: bool,
) -> io::Result<BTreeMap<String, Vec<Value>>> {
    let document: Value = serde_json::from_str(&fs::read_to_string(hook_path)?)
        .map_err(|error| invalid_data(format!("invalid {}: {error}", hook_path.display())))?;
    let hooks = document
        .get("hooks")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data(format!("{} needs a `hooks` object", hook_path.display())))?;
    let plugin_data = root.join(".crowded/plugin-data").join(name);
    let mut adapted = BTreeMap::new();
    for (event, handlers) in hooks {
        let mut handlers = handlers.as_array().cloned().ok_or_else(|| {
            invalid_data(format!(
                "{} `hooks.{event}` must contain an array",
                hook_path.display()
            ))
        })?;
        for handler in &mut handlers {
            adapt_hook_commands(handler, plugin_root, &plugin_data, is_codex);
        }
        adapted.insert(event.clone(), handlers);
    }
    let vendor = if is_codex { "Codex" } else { "Claude" };
    for (event, handlers) in &mut adapted {
        if FOREIGN_ONLY_EVENTS.contains(&event.as_str()) {
            return Err(invalid_data(format!(
                "{}: `{event}` is not a {vendor} hook event",
                hook_path.display()
            )));
        }
        for handler in handlers {
            let mut commands = Vec::new();
            collect_hook_commands(handler, &mut commands);
            for command in commands {
                if let Some(agent) = foreign_agent(command, is_codex) {
                    return Err(invalid_data(format!(
                        "{}: `{event}` targets agent `{agent}`, not {vendor}",
                        hook_path.display()
                    )));
                }
                // Only `command` is checked: `commandWindows` runs the same
                // script through `$env:` variables, not the expanded root.
                if let Some(script) = missing_plugin_script(command, plugin_root)? {
                    return Err(invalid_data(format!(
                        "{}: `{event}` runs {}, which the plugin does not ship",
                        hook_path.display(),
                        script.display()
                    )));
                }
            }
        }
    }
    Ok(adapted)
}

/// A path inside the plugin root that an adapted command runs but the plugin
/// does not ship. Such a hook would fail on every event, so it is never written.
/// The env prefix names the root itself, which always exists.
fn missing_plugin_script(command: &str, plugin_root: &Path) -> io::Result<Option<PathBuf>> {
    // Windows `Path::join` keeps the separators already in each component, so
    // the same directory can be spelled with `\` in one place and `/` in
    // another (install root from two joins vs a hook command from one join).
    // Compare in one spelling; both separators are one byte so indices line up.
    let root = plugin_root.to_string_lossy().replace('\\', "/");
    let command = command.replace('\\', "/");
    let mut rest = command.as_str();
    while let Some(start) = rest.find(root.as_str()) {
        let quote = rest[..start]
            .chars()
            .next_back()
            .filter(|character| matches!(character, '"' | '\''));
        let tail = &rest[start + root.len()..];
        let end = tail
            .find(|character: char| match quote {
                Some(quote) => character == quote,
                None => {
                    character.is_whitespace() || matches!(character, '"' | '\'' | ';' | '&' | '|')
                }
            })
            .unwrap_or(tail.len());
        let reference = &tail[..end];
        rest = &tail[end..];
        // `<root>-other` is a different directory, not a path inside the root.
        let Some(relative) = reference.strip_prefix(['/', '\\']) else {
            continue;
        };
        let relative = relative.trim_start_matches(['/', '\\']);
        if relative.is_empty() {
            continue;
        }
        let script = plugin_root.join(relative);
        if !script.try_exists()? {
            return Ok(Some(script));
        }
    }
    Ok(None)
}

fn hook_commands(entries: &BTreeMap<String, Vec<Value>>) -> Vec<&str> {
    let mut commands = Vec::new();
    for handlers in entries.values() {
        for handler in handlers {
            collect_hook_commands(handler, &mut commands);
        }
    }
    commands
}

fn collect_hook_commands<'a>(value: &'a Value, commands: &mut Vec<&'a str>) {
    match value {
        Value::Array(values) => {
            for value in values {
                collect_hook_commands(value, commands);
            }
        }
        Value::Object(object) => {
            if let Some(command) = object.get("command").and_then(Value::as_str) {
                commands.push(command);
            }
            for value in object.values() {
                collect_hook_commands(value, commands);
            }
        }
        _ => {}
    }
}

fn adapt_hook_commands(
    value: &mut Value,
    plugin_root: &Path,
    plugin_data: &Path,
    windows_command: bool,
) {
    match value {
        Value::Array(values) => {
            for value in values {
                adapt_hook_commands(value, plugin_root, plugin_data, windows_command);
            }
        }
        Value::Object(object) => {
            let windows = windows_command
                .then(|| {
                    object
                        .get("commandWindows")
                        .or_else(|| object.get("command"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .flatten();
            if let Some(Value::String(command)) = object.get_mut("command") {
                let root = plugin_root.to_string_lossy();
                let data = plugin_data.to_string_lossy();
                let adapted = command
                    .replace("${CLAUDE_PLUGIN_ROOT}", &root)
                    .replace("$CLAUDE_PLUGIN_ROOT", &root)
                    .replace("${PLUGIN_ROOT}", &root)
                    .replace("$PLUGIN_ROOT", &root);
                *command = format!("{}{adapted}", command_env_prefix(&root, &data));
            }
            if let Some(command) = windows {
                let root = plugin_root.to_string_lossy();
                let data = plugin_data.to_string_lossy();
                let adapted = command
                    .replace("${CLAUDE_PLUGIN_ROOT}", "$env:CLAUDE_PLUGIN_ROOT")
                    .replace("$CLAUDE_PLUGIN_ROOT", "$env:CLAUDE_PLUGIN_ROOT")
                    .replace("${PLUGIN_ROOT}", "$env:PLUGIN_ROOT")
                    .replace("$PLUGIN_ROOT", "$env:PLUGIN_ROOT");
                object.insert(
                    "commandWindows".into(),
                    Value::String(format!(
                        "{}{adapted}",
                        command_windows_env_prefix(&root, &data)
                    )),
                );
            }
            for value in object.values_mut() {
                adapt_hook_commands(value, plugin_root, plugin_data, windows_command);
            }
        }
        _ => {}
    }
}

fn adapter_link_target(name: &str, installed: &Path, source: &Path, file: &OsStr) -> PathBuf {
    #[cfg(windows)]
    {
        let mut absolute = PathBuf::new();
        absolute.extend(installed.components());
        absolute.extend(source.components());
        absolute.push(file);
        absolute
    }
    #[cfg(not(windows))]
    {
        let _ = installed;
        PathBuf::from("../../")
            .join(INSTALLS_DIRECTORY)
            .join(name)
            .join(source)
            .join(file)
    }
}

/// v2 ships its OpenCode entry inside the marketplace-selected Claude plugin,
/// not at the install root. Link it under the conventional name so the existing
/// OpenCode load machinery sees it.
fn collect_bundled_opencode_link(
    name: &str,
    installed: &Path,
    source: Option<&Path>,
    links: &mut Vec<AdapterLink>,
) -> io::Result<()> {
    let Some(source) = source else {
        return Ok(());
    };
    let relative = source.join("opencode/plugin.js");
    if !installed.join(&relative).try_exists()? {
        return Ok(());
    }
    // A linked or escaping entry must not become an OpenCode plugin.
    safe_plugin_file(installed, &relative.to_string_lossy())?;
    let path = Path::new(".opencode/plugins").join(format!("{name}.js"));
    if links.iter().any(|link| link.path == path) {
        return Ok(());
    }
    links.push(AdapterLink {
        path,
        target: adapter_link_target(
            name,
            installed,
            &source.join("opencode"),
            OsStr::new("plugin.js"),
        ),
        copied: false,
    });
    links.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(())
}

fn collect_adapter_links(
    name: &str,
    installed: &Path,
    relative_directory: &str,
    links: &mut Vec<AdapterLink>,
) -> io::Result<()> {
    let source = installed.join(relative_directory);
    let entries = match fs::read_dir(&source) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let metadata = entry.file_type()?;
        if metadata.is_symlink() {
            return Err(invalid_data(format!(
                "{} must not be a symbolic link",
                entry.path().display()
            )));
        }
        if !metadata.is_file() {
            continue;
        }
        let file = entry.file_name();
        let path = entry.path();
        let extension = path.extension().and_then(|extension| extension.to_str());
        let supported = match relative_directory {
            ".opencode/plugins" => {
                matches!(extension, Some("js" | "mjs" | "cjs" | "ts"))
            }
            ".opencode/command" => extension == Some("md"),
            _ => false,
        };
        if !supported {
            continue;
        }
        links.push(AdapterLink {
            path: Path::new(relative_directory).join(&file),
            // Windows parses file-symlink targets literally in the kernel:
            // a relative target that traverses upward fails on follow
            // (ERROR_INVALID_NAME), even though normal file APIs resolve
            // the same path. Directory junctions already use absolute
            // targets, so file links do the same on Windows (built
            // component-wise so no mixed separators survive). Unix keeps
            // relative targets.
            target: adapter_link_target(name, installed, Path::new(relative_directory), &file),
            copied: false,
        });
    }
    links.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(())
}

fn prepare_hook_enable(root: &Path, hooks: &AdapterHooks) -> io::Result<HookUpdate> {
    let path = root.join(&hooks.path);
    let original = read_optional_regular(&path)?;
    let mut document = parse_json_object(original.as_deref(), &path)?;
    let configured = document
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| invalid_data(format!("{} `hooks` must be an object", path.display())))?;
    for (event, additions) in &hooks.entries {
        let handlers = configured
            .entry(event)
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .ok_or_else(|| {
                invalid_data(format!(
                    "{} `hooks.{event}` must be an array",
                    path.display()
                ))
            })?;
        for addition in additions {
            if handlers.contains(addition) {
                return Err(invalid_input(format!(
                    "{} already contains the `{event}` adapter hook",
                    path.display()
                )));
            }
            handlers.push(addition.clone());
        }
    }
    let mut generated = serde_json::to_string_pretty(&document).map_err(io::Error::other)?;
    generated.push('\n');
    let mut managed = hooks.clone();
    managed.created = original.is_none();
    Ok(HookUpdate {
        managed,
        original,
        generated: Some(generated),
    })
}

fn prepare_hook_disable(root: &Path, name: &str, hooks: &AdapterHooks) -> io::Result<HookUpdate> {
    let path = root.join(&hooks.path);
    let original = read_optional_regular(&path)?;
    let mut document = parse_json_object(original.as_deref(), &path)?;
    let root_object = document.as_object_mut().unwrap();
    let configured = match root_object.get_mut("hooks") {
        Some(Value::Object(configured)) => Some(configured),
        Some(_) => {
            return Err(invalid_data(format!(
                "{} `hooks` must be an object",
                path.display()
            )));
        }
        None => None,
    };
    let Some(configured) = configured else {
        println!(
            "skipping {}: the adapter hooks are already gone",
            path.display()
        );
        let generated = if hooks.created && root_object.is_empty() {
            None
        } else {
            let mut output = serde_json::to_string_pretty(&document).map_err(io::Error::other)?;
            output.push('\n');
            Some(output)
        };
        return Ok(HookUpdate {
            managed: hooks.clone(),
            original,
            generated,
        });
    };
    let (command_prefix, command_windows_prefix, root_text) = hook_owner_texts(root, name, hooks);
    let owners = HookOwners {
        command_prefix: &command_prefix,
        command_windows_prefix: &command_windows_prefix,
        root: &root_text,
    };
    for (event, removals) in &hooks.entries {
        let Some(handlers) = configured.get_mut(event).and_then(Value::as_array_mut) else {
            println!(
                "skipping {}: the `{event}` adapter hook is already gone",
                path.display()
            );
            continue;
        };
        for removal in removals {
            match managed_hook_position(handlers, removal, Some(&owners)) {
                HookMatch::Found {
                    position,
                    owned: false,
                } => {
                    handlers.remove(position);
                }
                HookMatch::Found {
                    position,
                    owned: true,
                } => {
                    if strip_owned_hook_commands(&mut handlers[position], removal, &owners) {
                        handlers.remove(position);
                    }
                }
                HookMatch::Missing => {
                    println!(
                        "skipping {}: the `{event}` adapter hook is already gone",
                        path.display()
                    );
                }
                HookMatch::Ambiguous => {
                    return Err(invalid_data(format!(
                        "{} contains more than one Crowded-managed `{event}` adapter hook",
                        path.display()
                    )));
                }
            }
        }
        if handlers.is_empty() {
            configured.remove(event);
        }
    }
    if configured.is_empty() {
        root_object.remove("hooks");
    }
    let generated = if hooks.created && root_object.is_empty() {
        None
    } else {
        let mut output = serde_json::to_string_pretty(&document).map_err(io::Error::other)?;
        output.push('\n');
        Some(output)
    };
    Ok(HookUpdate {
        managed: hooks.clone(),
        original,
        generated,
    })
}

/// The env prefixes (POSIX, PowerShell) and plugin root an enabled adapter
/// wrote ahead of its hook commands.
fn hook_owner_texts(root: &Path, name: &str, hooks: &AdapterHooks) -> (String, String, String) {
    let install_root = root.join(INSTALLS_DIRECTORY).join(name);
    let plugin_root = hooks.plugin_root.as_deref().unwrap_or(&install_root);
    let plugin_data = root.join(".crowded/plugin-data").join(name);
    let root_text = plugin_root.to_string_lossy().into_owned();
    let data_text = plugin_data.to_string_lossy().into_owned();
    (
        command_env_prefix(&root_text, &data_text),
        command_windows_env_prefix(&root_text, &data_text),
        root_text,
    )
}

/// Tells whether an enabled adapter owns a hook handler in `path`, a
/// `.claude/settings.local.json` or `.codex/hooks.json` of some workspace. Only
/// the state of `plugins`, the plugins the file's adapter handlers name, is
/// read, so another plugin's broken state never blocks the caller. The adapter
/// must have recorded hooks for that file and event, and the handler must match
/// one the way disable finds it, or carry the adapter's exact env prefix and
/// run only scripts the plugin still ships; a handler written under an older
/// plugin root does not. A plugin without adapter state has no enabled
/// adapter; its unreadable state is an error, so a caller never drops hooks it
/// cannot account for.
pub(crate) fn adapter_hook_owner(
    path: &Path,
    plugins: &BTreeSet<String>,
) -> io::Result<impl Fn(&str, &Value) -> bool> {
    let mut owned = Vec::new();
    let root = path
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new(""));
    for name in plugins {
        // A name that is not a plugin name cannot have adapter state.
        if validate_name("plugin", name).is_err() {
            continue;
        }
        let state_path = root.join(INSTALLS_DIRECTORY).join(name).join(ADAPTER_FILE);
        let text = match fs::read_to_string(&state_path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let state: AdapterState = serde_json::from_str(&text)
            .map_err(|error| invalid_data(format!("invalid {}: {error}", state_path.display())))?;
        if state.version != ADAPTER_VERSION {
            return Err(invalid_data(format!(
                "{} uses unsupported adapter state version {}",
                state_path.display(),
                state.version
            )));
        }
        for hooks in state.hooks {
            if root.join(&hooks.path) != path {
                continue;
            }
            let texts = hook_owner_texts(root, name, &hooks);
            for (event, entries) in hooks.entries {
                for entry in entries {
                    owned.push((event.clone(), entry, texts.clone()));
                }
            }
        }
    }
    Ok(move |event: &str, handler: &Value| {
        owned
            .iter()
            .any(|(owned_event, entry, (prefix, windows_prefix, root))| {
                let owners = HookOwners {
                    command_prefix: prefix,
                    command_windows_prefix: windows_prefix,
                    root,
                };
                owned_event == event
                    && ((has_owner_prefix(handler, &owners) && ships_its_scripts(handler, root))
                        || matches!(
                            managed_hook_position(
                                std::slice::from_ref(handler),
                                entry,
                                Some(&owners)
                            ),
                            HookMatch::Found { .. }
                        ))
            })
    })
}

/// No command of the handler runs a script missing from the plugin root. An
/// unreadable path counts as present, so a hook is never dropped on a guess.
fn ships_its_scripts(handler: &Value, plugin_root: &str) -> bool {
    let mut commands = Vec::new();
    collect_hook_commands(handler, &mut commands);
    commands.into_iter().all(|command| {
        !matches!(
            missing_plugin_script(command, Path::new(plugin_root)),
            Ok(Some(_))
        )
    })
}

fn parse_json_object(original: Option<&str>, path: &Path) -> io::Result<Value> {
    let document: Value = match original {
        Some(original) => serde_json::from_str(original)
            .map_err(|error| invalid_data(format!("invalid {}: {error}", path.display())))?,
        None => serde_json::json!({}),
    };
    if document.is_object() {
        Ok(document)
    } else {
        Err(invalid_data(format!(
            "{} must contain a JSON object",
            path.display()
        )))
    }
}

fn read_optional_regular(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(invalid_input(format!(
            "{} must not be a symbolic link",
            path.display()
        ))),
        Ok(metadata) if metadata.is_file() => fs::read_to_string(path).map(Some),
        Ok(_) => Err(invalid_input(format!(
            "{} must be a regular file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn apply_hook_update(root: &Path, update: &HookUpdate) -> io::Result<()> {
    let path = root.join(&update.managed.path);
    match &update.generated {
        Some(contents) => write_text_atomic(&path, contents),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn rollback_hooks(root: &Path, updates: &[HookUpdate]) {
    for update in updates.iter().rev() {
        let path = root.join(&update.managed.path);
        match &update.original {
            Some(original) => {
                let _ = write_text_atomic(&path, original);
            }
            None => {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn rollback_links(root: &Path, links: &[AdapterLink]) {
    for link in links.iter().rev() {
        let _ = fs::remove_file(root.join(&link.path));
    }
}

fn restore_links(root: &Path, links: &[AdapterLink]) {
    for link in links {
        let path = root.join(&link.path);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if link.copied {
            let _ = copy_adapter_file(&path, &link.target);
        } else {
            let _ = symlink(&link.target, path);
        }
    }
}

fn create_adapter_link(path: &Path, target: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        symlink(target, path)?;
        Ok(false)
    }
    #[cfg(windows)]
    {
        match symlink(target, path) {
            Ok(()) => Ok(false),
            Err(error) if error.raw_os_error() == Some(1314) => {
                copy_adapter_file(path, target)?;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

fn copy_adapter_file(path: &Path, target: &Path) -> io::Result<()> {
    match fs::copy(adapter_source(path, target)?, path) {
        Ok(_) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(path);
            Err(error)
        }
    }
}

fn adapter_source(path: &Path, target: &Path) -> io::Result<PathBuf> {
    path.parent()
        .map(|parent| parent.join(target))
        .ok_or_else(|| invalid_input("adapter link has no parent"))
}

fn write_text_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid_input("managed file has no parent"))?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".crowded-adapter-{}-{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos()
    ));
    fs::write(&temporary, contents)?;
    if let Ok(metadata) = fs::metadata(path) {
        fs::set_permissions(&temporary, metadata.permissions())?;
    }
    match fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(temporary);
            Err(error)
        }
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn command_env_prefix(root: &str, data: &str) -> String {
    format!(
        "CLAUDE_PLUGIN_ROOT={} PLUGIN_ROOT={} CLAUDE_PLUGIN_DATA={} PLUGIN_DATA={} ",
        shell_quote(root),
        shell_quote(root),
        shell_quote(data),
        shell_quote(data)
    )
}

fn command_windows_env_prefix(root: &str, data: &str) -> String {
    format!(
        "$env:CLAUDE_PLUGIN_ROOT={}; $env:PLUGIN_ROOT={}; $env:CLAUDE_PLUGIN_DATA={}; $env:PLUGIN_DATA={}; ",
        powershell_quote(root),
        powershell_quote(root),
        powershell_quote(data),
        powershell_quote(data)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn codex_hooks_get_powershell_commands() {
        let root = Path::new(r"C:\Plugin O'Brien");
        let data = Path::new(r"C:\Data O'Brien");
        let mut hook = serde_json::json!({
            "command": "node \"${PLUGIN_ROOT}/hooks/codex/pretooluse.mjs\""
        });

        adapt_hook_commands(&mut hook, root, data, true);

        assert_eq!(
            hook["commandWindows"],
            r#"$env:CLAUDE_PLUGIN_ROOT='C:\Plugin O''Brien'; $env:PLUGIN_ROOT='C:\Plugin O''Brien'; $env:CLAUDE_PLUGIN_DATA='C:\Data O''Brien'; $env:PLUGIN_DATA='C:\Data O''Brien'; node "$env:PLUGIN_ROOT/hooks/codex/pretooluse.mjs""#
        );
    }

    fn fixture_root() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "crowded-adapter-test-{}-{nonce}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join(".claude")).unwrap();
        root
    }

    fn write_json(path: &Path, value: &Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    }

    fn write_record(installed: &Path, name: &str) {
        fs::create_dir_all(installed).unwrap();
        fs::write(
            installed.join(".crowded-install.toml"),
            format!(
                "name = \"{name}\"\nversion = \"2.2.4\"\nsource = \"local\"\nrevision = \"fixture\"\nskills = []\n"
            ),
        )
        .unwrap();
    }

    /// A small v2-shaped plugin: hookless root bundle, a marketplace naming the
    /// nested Claude plugin, Gemini conventional hooks, and Codex hooks.
    fn v2_fixture(root: &Path, name: &str) -> PathBuf {
        let installed = root.join(INSTALLS_DIRECTORY).join(name);
        write_record(&installed, name);
        write_json(
            &installed.join(".claude-plugin/plugin.json"),
            &serde_json::json!({"name": name, "version": "2.2.4", "skills": "./skills/"}),
        );
        write_json(
            &installed.join(".claude-plugin/marketplace.json"),
            &serde_json::json!({
                "name": name,
                "plugins": [{"name": name, "source": "./plugins/claude-code"}]
            }),
        );
        write_json(
            &installed.join("hooks/hooks.json"),
            &serde_json::json!({"hooks": {"PreCompress": [{"hooks": [{
                "type": "command", "command": "node hooks.js --agent gemini"
            }]}]}}),
        );
        let claude = installed.join("plugins/claude-code");
        write_json(
            &claude.join(".claude-plugin/plugin.json"),
            &serde_json::json!({
                "name": name, "version": "2.2.4", "hooks": "./hooks/claude-code.json"
            }),
        );
        write_json(
            &claude.join("hooks/claude-code.json"),
            &serde_json::json!({"hooks": {"SessionStart": [{"hooks": [{
                "type": "command",
                "command": "node \"${CLAUDE_PLUGIN_ROOT}/hook.mjs\" --agent claude-code"
            }]}]}}),
        );
        fs::write(claude.join("hook.mjs"), "").unwrap();
        // The root Codex manifest is stale in v2: its scripts are not shipped.
        write_json(
            &installed.join(".codex-plugin/plugin.json"),
            &serde_json::json!({
                "name": name, "version": "2.2.4", "hooks": "./.codex-plugin/hooks.json"
            }),
        );
        write_json(
            &installed.join(".codex-plugin/hooks.json"),
            &serde_json::json!({"hooks": {"SessionStart": [{"hooks": [{
                "type": "command",
                "command": "node \"${PLUGIN_ROOT}/hooks/codex/sessionstart.mjs\""
            }]}]}}),
        );
        write_json(
            &installed.join(".agents/plugins/marketplace.json"),
            &serde_json::json!({
                "name": name,
                "plugins": [{
                    "name": name,
                    "source": {"source": "local", "path": "./plugins/claude-code"}
                }]
            }),
        );
        write_json(
            &claude.join(".codex-plugin/plugin.json"),
            &serde_json::json!({
                "name": name, "version": "2.2.4", "hooks": "./.codex-plugin/hooks.json"
            }),
        );
        write_json(
            &claude.join(".codex-plugin/hooks.json"),
            &serde_json::json!({"hooks": {"SessionStart": [{"hooks": [{
                "type": "command",
                "command": "node \"${PLUGIN_ROOT}/hook.mjs\" --agent codex"
            }]}]}}),
        );
        let bundle = claude.join("opencode/plugin.js");
        fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        fs::write(&bundle, "export default {};\n").unwrap();
        installed
    }

    fn write_url_record(installed: &Path, name: &str) {
        fs::write(
            installed.join(".crowded-install.toml"),
            format!(
                "name = \"{name}\"\nversion = \"2.2.4\"\nsource = \"https://github.com/DietrichGebert/ponytail.git\"\nrevision = \"fixture\"\nskills = []\n"
            ),
        )
        .unwrap();
    }

    /// A Codex marketplace with an arbitrary source shape, a matching install
    /// record, and a root Codex hook file whose script exists in the root.
    fn codex_marketplace_fixture(root: &Path, name: &str, source: Value) -> PathBuf {
        let installed = v2_fixture(root, name);
        write_url_record(&installed, name);
        write_json(
            &installed.join(".agents/plugins/marketplace.json"),
            &serde_json::json!({
                "name": name,
                "plugins": [{"name": name, "source": source}]
            }),
        );
        write_json(
            &installed.join(".codex-plugin/plugin.json"),
            &serde_json::json!({
                "name": name,
                "version": "2.2.4",
                "hooks": "./hooks/codex.json"
            }),
        );
        write_json(
            &installed.join("hooks/codex.json"),
            &serde_json::json!({"hooks": {"SessionStart": [{"hooks": [{
                "type": "command",
                "command": "node \"${PLUGIN_ROOT}/hook.mjs\" --agent codex"
            }]}]}}),
        );
        fs::write(installed.join("hook.mjs"), "").unwrap();
        installed
    }

    #[test]
    fn marketplace_entry_becomes_the_claude_plugin_root() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");

        let plan = adapter_plan(&root, "example").unwrap();
        let claude = plan
            .hooks
            .iter()
            .find(|hooks| hooks.path == Path::new(".claude/settings.local.json"))
            .unwrap();
        let commands = hook_commands(&claude.entries).join(" ");
        // adapt_hook_commands writes the platform's native separators; the
        // existing hook tests normalise the same way before comparing paths.
        let normalized = commands.replace('\\', "/");
        assert!(
            normalized.contains(&format!(
                "{}/plugins/claude-code/hook.mjs",
                installed.display().to_string().replace('\\', "/")
            )),
            "{commands}"
        );
        assert!(commands.contains("--agent claude-code"), "{commands}");
        assert!(!commands.contains("gemini"), "{commands}");
        assert!(claude.entries.keys().all(|event| event == "SessionStart"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ambiguous_and_escaping_marketplace_sources_are_refused() {
        for source in ["../outside", "./plugins/../claude-code", "/tmp"] {
            let root = fixture_root();
            let installed = v2_fixture(&root, "example");
            write_json(
                &installed.join(".claude-plugin/marketplace.json"),
                &serde_json::json!({
                    "name": "example",
                    "plugins": [{"name": "example", "source": source}]
                }),
            );

            assert!(adapter_plan(&root, "example").is_err(), "{source}");
            assert!(!root.join(".claude/settings.local.json").exists());
            fs::remove_dir_all(root).unwrap();
        }

        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        write_json(
            &installed.join(".claude-plugin/marketplace.json"),
            &serde_json::json!({
                "name": "example",
                "plugins": [
                    {"name": "example", "source": "./plugins/claude-code"},
                    {"name": "example", "source": "./plugins/claude-code"}
                ]
            }),
        );
        assert!(adapter_plan(&root, "example").is_err());
        assert!(!root.join(".claude/settings.local.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_marketplace_source_is_refused() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        // A symlink to another valid plugin layout: only the symlink check
        // can refuse it, so removing that check turns this test red.
        let target = installed.join("plugins/claude-code");
        symlink(&target, installed.join("linked")).unwrap();
        write_json(
            &installed.join(".claude-plugin/marketplace.json"),
            &serde_json::json!({
                "name": "example",
                "plugins": [{"name": "example", "source": "./linked"}]
            }),
        );

        assert!(adapter_plan(&root, "example").is_err());
        assert!(!root.join(".claude/settings.local.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_follows_its_marketplace_to_the_plugin_root() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");

        let plan = adapter_plan(&root, "example").unwrap();
        let codex = plan
            .hooks
            .iter()
            .find(|hooks| hooks.path == Path::new(".codex/hooks.json"))
            .unwrap();
        let selected = installed.join("plugins").join("claude-code");
        assert_eq!(codex.plugin_root.as_deref(), Some(selected.as_path()));
        let commands = hook_commands(&codex.entries).join(" ").replace('\\', "/");
        assert!(
            commands.contains(&format!(
                "{}/plugins/claude-code/hook.mjs\" --agent codex",
                installed.display().to_string().replace('\\', "/")
            )),
            "{commands}"
        );
        assert!(!commands.contains("hooks/codex"), "{commands}");

        enable_adapters(&root, "example").unwrap();
        let written = fs::read_to_string(root.join(".codex/hooks.json")).unwrap();
        assert!(!written.contains("hooks/codex"), "{written}");
        assert!(written.contains("hook.mjs"), "{written}");
        // Disable rebuilds ownership from the recorded marketplace root.
        disable_adapters(&root, "example").unwrap();
        assert!(!root.join(".codex/hooks.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_url_marketplace_source_uses_root_hooks() {
        let root = fixture_root();
        let installed = codex_marketplace_fixture(
            &root,
            "example",
            serde_json::json!({
                "source": "url",
                "url": "https://github.com/DietrichGebert/ponytail.git",
                "ref": "main"
            }),
        );

        let plan = adapter_plan(&root, "example").unwrap();
        let codex = plan
            .hooks
            .iter()
            .find(|hooks| hooks.path == Path::new(".codex/hooks.json"))
            .unwrap();
        assert_eq!(codex.plugin_root.as_deref(), Some(installed.as_path()));
        let commands = hook_commands(&codex.entries).join(" ").replace('\\', "/");
        assert!(
            commands.contains(&format!(
                "{}/hook.mjs",
                installed.display().to_string().replace('\\', "/")
            )),
            "{commands}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_url_marketplace_source_with_hookless_root_manifest_is_refused() {
        let root = fixture_root();
        let installed = codex_marketplace_fixture(
            &root,
            "example",
            serde_json::json!({
                "source": "url",
                "url": "https://github.com/DietrichGebert/ponytail.git"
            }),
        );
        write_json(
            &installed.join(".codex-plugin/plugin.json"),
            &serde_json::json!({"name": "example", "version": "2.2.4", "skills": "./skills/"}),
        );

        let error = adapter_plan(&root, "example").err().unwrap();
        assert!(
            error.to_string().contains("needs a local source path"),
            "{error}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_different_marketplace_url_is_refused() {
        let root = fixture_root();
        codex_marketplace_fixture(
            &root,
            "example",
            serde_json::json!({"source": "url", "url": "https://example.invalid/different.git"}),
        );

        let error = adapter_plan(&root, "example").err().unwrap();
        assert!(
            error.to_string().contains("needs a local source path"),
            "{error}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsupported_non_local_marketplace_sources_are_refused() {
        for source in [
            serde_json::json!({"source": "github", "url": "https://github.com/DietrichGebert/ponytail.git"}),
            serde_json::json!({"url": "https://github.com/DietrichGebert/ponytail.git"}),
            serde_json::json!({"source": "url"}),
        ] {
            let root = fixture_root();
            codex_marketplace_fixture(&root, "example", source);
            let error = adapter_plan(&root, "example").err().unwrap();
            assert!(
                error.to_string().contains("needs a local source path"),
                "{error}"
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn marketplace_url_matches_the_install_record_after_trimming() {
        for url in [
            "https://github.com/DietrichGebert/ponytail",
            "https://github.com/DietrichGebert/ponytail.git/",
        ] {
            let root = fixture_root();
            let installed = codex_marketplace_fixture(
                &root,
                "example",
                serde_json::json!({"source": "url", "url": url}),
            );
            let plan = adapter_plan(&root, "example").unwrap();
            let codex = plan
                .hooks
                .iter()
                .find(|hooks| hooks.path == Path::new(".codex/hooks.json"))
                .unwrap();
            assert_eq!(
                codex.plugin_root.as_deref(),
                Some(installed.as_path()),
                "{url}"
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn ambiguous_and_escaping_codex_marketplace_sources_are_refused() {
        let sources = [
            serde_json::json!([{"name": "example", "source": {"source": "local", "path": "../outside"}}]),
            serde_json::json!([{"name": "example", "source": {"source": "local", "path": "/tmp"}}]),
            serde_json::json!([{"name": "example", "source": {"source": "url", "url": "https://example.invalid"}}]),
            serde_json::json!([
                {"name": "example", "source": {"source": "local", "path": "./plugins/claude-code"}},
                {"name": "example", "source": {"source": "local", "path": "./plugins/claude-code"}}
            ]),
        ];
        for plugins in sources {
            let root = fixture_root();
            let installed = v2_fixture(&root, "example");
            write_json(
                &installed.join(".agents/plugins/marketplace.json"),
                &serde_json::json!({"name": "example", "plugins": plugins}),
            );

            assert!(adapter_plan(&root, "example").is_err(), "{plugins}");
            assert!(enable_adapters(&root, "example").is_err(), "{plugins}");
            assert!(!root.join(".codex/hooks.json").exists());
            assert!(!root.join(".claude/settings.local.json").exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_codex_marketplace_source_is_refused() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        symlink(
            installed.join("plugins/claude-code"),
            installed.join("linked"),
        )
        .unwrap();
        write_json(
            &installed.join(".agents/plugins/marketplace.json"),
            &serde_json::json!({
                "name": "example",
                "plugins": [{"name": "example", "source": {"source": "local", "path": "./linked"}}]
            }),
        );

        assert!(adapter_plan(&root, "example").is_err());
        assert!(enable_adapters(&root, "example").is_err());
        assert!(!root.join(".codex/hooks.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_hook_whose_script_is_missing_is_refused_before_writing() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        // Without the Codex marketplace the stale root manifest is used, and
        // its hooks/codex/*.mjs scripts are not shipped.
        fs::remove_file(installed.join(".agents/plugins/marketplace.json")).unwrap();

        let error = adapter_plan(&root, "example").err().unwrap();
        assert!(error.to_string().contains("does not ship"), "{error}");
        assert!(enable_adapters(&root, "example").is_err());
        assert!(!root.join(".codex/hooks.json").exists());
        assert!(!root.join(".claude/settings.local.json").exists());
        assert!(!root.join(".opencode").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_plugin_script_ignores_the_root_itself_and_siblings() {
        let root = fixture_root();
        let plugin = root.join("plugin");
        fs::create_dir_all(plugin.join("scripts dir")).unwrap();
        fs::write(plugin.join("scripts dir/run.mjs"), "").unwrap();
        let plugin_text = plugin.display().to_string();
        let data = root.join("data");
        let prefix = command_env_prefix(&plugin_text, &data.to_string_lossy());

        let shipped = format!("{prefix}node \"{plugin_text}/scripts dir/run.mjs\"");
        assert!(missing_plugin_script(&shipped, &plugin).unwrap().is_none());
        let sibling = format!("{prefix}node {plugin_text}-other/run.mjs");
        assert!(missing_plugin_script(&sibling, &plugin).unwrap().is_none());
        let missing = format!("{prefix}node {plugin_text}/gone.mjs --flag");
        assert_eq!(
            missing_plugin_script(&missing, &plugin).unwrap(),
            Some(plugin.join("gone.mjs"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_plugin_script_matches_across_separator_spellings() {
        // Windows `Path::join` keeps separators in components, so the same dir
        // can be spelled with `\` in the command and `/` in `plugin_root`.
        let root = fixture_root();
        let plugin = root.join("plugin");
        fs::create_dir_all(&plugin).unwrap();
        let backslash_root = plugin.display().to_string().replace('/', "\\");
        let missing = format!("node {backslash_root}/gone.mjs");
        assert_eq!(
            missing_plugin_script(&missing, &plugin).unwrap(),
            Some(plugin.join("gone.mjs"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn claude_hook(root: &Path, name: &str, event: &str, command: &str) {
        write_json(
            &root
                .join(INSTALLS_DIRECTORY)
                .join(name)
                .join("plugins/claude-code/hooks/claude-code.json"),
            &serde_json::json!({
                "hooks": {event: [{"hooks": [{"type": "command", "command": command}]}]}
            }),
        );
    }

    #[test]
    fn bundled_opencode_plugin_is_linked() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        #[cfg(not(windows))]
        let _ = &installed;

        let plan = adapter_plan(&root, "example").unwrap();
        let link = plan
            .links
            .iter()
            .find(|link| link.path == Path::new(".opencode/plugins/example.js"))
            .unwrap();
        // Windows link targets are absolute (a relative target traversing up
        // fails when followed); Unix keeps the relative form. This mirrors
        // collect_adapter_links, which the bundled link reuses.
        #[cfg(windows)]
        assert_eq!(
            link.target,
            installed
                .join("plugins")
                .join("claude-code")
                .join("opencode")
                .join("plugin.js")
        );
        #[cfg(not(windows))]
        assert_eq!(
            link.target,
            PathBuf::from("../../")
                .join(INSTALLS_DIRECTORY)
                .join("example")
                .join("plugins/claude-code/opencode/plugin.js")
        );

        let state = enable_adapters(&root, "example").unwrap();
        assert!(
            state
                .links
                .iter()
                .any(|link| link.path == Path::new(".opencode/plugins/example.js"))
        );
        assert!(root.join(".opencode/plugins/example.js").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn a_symlinked_hooks_directory_is_refused_before_writing() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        let hooks = installed.join("plugins/claude-code/hooks");
        let outside = root.join("outside-hooks");
        fs::create_dir_all(&outside).unwrap();
        fs::rename(&hooks, &outside).unwrap();
        symlink(&outside, &hooks).unwrap();

        assert!(adapter_plan(&root, "example").is_err());
        assert!(!root.join(".claude/settings.local.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_opencode_directory_is_refused_before_writing() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        let opencode = installed.join("plugins/claude-code/opencode");
        let outside = root.join("outside-opencode");
        fs::create_dir_all(&outside).unwrap();
        fs::rename(&opencode, &outside).unwrap();
        symlink(&outside, &opencode).unwrap();

        assert!(adapter_plan(&root, "example").is_err());
        assert!(!root.join(".opencode/plugins/example.js").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_opencode_bundle_is_not_linked() {
        let root = fixture_root();
        let installed = v2_fixture(&root, "example");
        let bundle = installed.join("plugins/claude-code/opencode/plugin.js");
        fs::remove_file(&bundle).unwrap();
        fs::write(root.join("outside.js"), "export default {};\n").unwrap();
        symlink(root.join("outside.js"), &bundle).unwrap();

        assert!(adapter_plan(&root, "example").is_err());
        assert!(!root.join(".opencode/plugins/example.js").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_keeps_a_user_command_beside_a_nested_managed_hook() {
        let root = fixture_root();
        v2_fixture(&root, "example");
        enable_adapters(&root, "example").unwrap();
        let path = root.join(".claude/settings.local.json");
        let mut document: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // Put the user command INSIDE the managed handler: an exact-match
        // removal cannot see it, so ownership reconstruction must do the work.
        document["hooks"]["SessionStart"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "command", "command": "echo user-only"}));
        fs::write(&path, serde_json::to_string_pretty(&document).unwrap()).unwrap();

        disable_adapters(&root, "example").unwrap();

        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("user-only"), "{after}");
        assert!(!after.contains("--agent claude-code"), "{after}");
        assert!(!after.contains("hook.mjs"), "{after}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_refuses_an_ambiguous_duplicate_nested_managed_hook() {
        let root = fixture_root();
        v2_fixture(&root, "example");
        enable_adapters(&root, "example").unwrap();
        let path = root.join(".claude/settings.local.json");
        let mut document: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let handlers = document["hooks"]["SessionStart"].as_array_mut().unwrap();
        // Neither copy is byte-identical to the recorded entry, but both carry
        // the managed prefix and script, so ownership fallback sees two owners.
        let mut mixed = handlers[0].clone();
        mixed["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "command", "command": "echo user"}));
        handlers[0] = mixed.clone();
        handlers.push(mixed);
        let mutated = serde_json::to_string_pretty(&document).unwrap();
        fs::write(&path, format!("{mutated}\n")).unwrap();
        let before = fs::read(&path).unwrap();

        assert!(disable_adapters(&root, "example").is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_foreign_event_is_refused_before_any_write() {
        let root = fixture_root();
        v2_fixture(&root, "example");
        claude_hook(
            &root,
            "example",
            "BeforeAgent",
            "node hook.mjs --agent claude-code",
        );

        assert!(adapter_plan(&root, "example").is_err());
        assert!(enable_adapters(&root, "example").is_err());
        assert!(!root.join(".claude/settings.local.json").exists());
        assert!(
            !root
                .join(INSTALLS_DIRECTORY)
                .join("example/.crowded-adapters.json")
                .exists()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_known_foreign_agent_flag_is_refused() {
        let root = fixture_root();
        v2_fixture(&root, "example");
        claude_hook(
            &root,
            "example",
            "SessionStart",
            "node hook.mjs --agent gemini",
        );

        assert!(adapter_plan(&root, "example").is_err());
        assert!(!root.join(".claude/settings.local.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unknown_agent_flag_is_left_alone() {
        let root = fixture_root();
        v2_fixture(&root, "example");
        claude_hook(
            &root,
            "example",
            "SessionStart",
            "node hook.mjs --agent my-own-tool",
        );

        let plan = adapter_plan(&root, "example").unwrap();
        let claude = plan
            .hooks
            .iter()
            .find(|hooks| hooks.path == Path::new(".claude/settings.local.json"))
            .unwrap();
        assert!(
            hook_commands(&claude.entries)
                .join(" ")
                .contains("my-own-tool")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_root_without_a_marketplace_keeps_the_conventional_fallback() {
        let root = fixture_root();
        let installed = root.join(INSTALLS_DIRECTORY).join("example");
        write_record(&installed, "example");
        write_json(
            &installed.join(".claude-plugin/plugin.json"),
            &serde_json::json!({"name": "example", "version": "1.0.0"}),
        );
        write_json(
            &installed.join("hooks/hooks.json"),
            &serde_json::json!({"hooks": {"SessionStart": [{"hooks": [{
                "type": "command", "command": "node hooks.js"
            }]}]}}),
        );

        let plan = adapter_plan(&root, "example").unwrap();
        let claude = plan
            .hooks
            .iter()
            .find(|hooks| hooks.path == Path::new(".claude/settings.local.json"))
            .unwrap();
        assert!(
            hook_commands(&claude.entries)
                .join(" ")
                .contains("node hooks.js")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_opencode_link_is_not_reported_as_loaded() {
        // Windows cannot create a dangling file symlink without a privilege the
        // suite does not hold, so this case is Unix-only.
        let root = fixture_root();
        let installed = root.join(INSTALLS_DIRECTORY).join("example");
        fs::create_dir_all(installed.join("hooks")).unwrap();
        fs::write(installed.join("hooks/activate.js"), "export default {}").unwrap();
        fs::create_dir_all(root.join(".opencode/plugins")).unwrap();
        let target = PathBuf::from("../../.crowded/plugins/example/hooks/activate.js");
        symlink(&target, root.join(".opencode/plugins/example.js")).unwrap();
        let state = AdapterState {
            version: ADAPTER_VERSION,
            links: vec![AdapterLink {
                path: PathBuf::from(".opencode/plugins/example.js"),
                target,
                copied: false,
            }],
            hooks: Vec::new(),
        };
        fs::write(
            installed.join(ADAPTER_FILE),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();

        assert_eq!(
            loaded_opencode_files(&root, "example").unwrap(),
            [PathBuf::from(".opencode/plugins/example.js")]
        );

        fs::remove_file(installed.join("hooks/activate.js")).unwrap();
        assert!(loaded_opencode_files(&root, "example").unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    fn adapted_entry(root: &Path, script: &str) -> Value {
        let plugin_root = root.join(".crowded/plugins/example");
        let data = root.join(".crowded/plugin-data/example");
        let mut entry = serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": format!("node \"${{CLAUDE_PLUGIN_ROOT}}/hooks/{script}\"")
            }]
        });
        adapt_hook_commands(&mut entry, &plugin_root, &data, true);
        entry
    }

    fn recorded(path: &str, entries: &[(&str, Value)]) -> AdapterHooks {
        AdapterHooks {
            path: PathBuf::from(path),
            entries: entries
                .iter()
                .map(|(event, entry)| ((*event).to_owned(), vec![entry.clone()]))
                .collect(),
            created: false,
            plugin_root: None,
        }
    }

    fn write_hooks(root: &Path, document: &Value) {
        fs::write(
            root.join(".claude/settings.local.json"),
            document.to_string(),
        )
        .unwrap();
    }

    #[test]
    fn disable_removes_a_hook_rewritten_to_windows_form() {
        let root = fixture_root();
        let entry = adapted_entry(&root, "activate.js");
        let windows = entry["hooks"][0]["commandWindows"].clone();
        write_hooks(
            &root,
            &serde_json::json!({
                "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": windows}]}]}
            }),
        );
        let hooks = recorded(".claude/settings.local.json", &[("SessionStart", entry)]);

        let update = prepare_hook_disable(&root, "example", &hooks).unwrap();

        let generated: Value = serde_json::from_str(update.generated.as_deref().unwrap()).unwrap();
        assert!(generated.get("hooks").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_keeps_a_user_hook_without_the_crowded_prefix() {
        let root = fixture_root();
        let entry = adapted_entry(&root, "activate.js");
        let plugin_root = root.join(".crowded/plugins/example");
        let user_command = format!("node \"{}/hooks/activate.js\"", plugin_root.display());
        write_hooks(
            &root,
            &serde_json::json!({
                "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": user_command}]}]}
            }),
        );
        let hooks = recorded(".claude/settings.local.json", &[("SessionStart", entry)]);

        let update = prepare_hook_disable(&root, "example", &hooks).unwrap();

        let generated = update.generated.as_deref().unwrap();
        assert!(generated.contains("hooks/activate.js"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_refuses_two_owned_candidates_without_changing_the_file() {
        let root = fixture_root();
        let entry = adapted_entry(&root, "activate.js");
        let windows = entry["hooks"][0]["commandWindows"].clone();
        let document = serde_json::json!({
            "hooks": {"SessionStart": [
                {"hooks": [{"type": "command", "command": windows}]},
                {"hooks": [{"type": "command", "command": windows}]}
            ]}
        });
        write_hooks(&root, &document);
        let hooks = recorded(".claude/settings.local.json", &[("SessionStart", entry)]);

        let error = prepare_hook_disable(&root, "example", &hooks)
            .err()
            .expect("two owned candidates must be refused");

        assert!(error.to_string().contains("more than one"));
        assert_eq!(
            fs::read_to_string(root.join(".claude/settings.local.json")).unwrap(),
            document.to_string()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_skips_a_missing_hooks_section_and_keeps_other_settings() {
        let root = fixture_root();
        let entry = adapted_entry(&root, "activate.js");
        write_hooks(&root, &serde_json::json!({"keep": true}));
        let hooks = recorded(".claude/settings.local.json", &[("SessionStart", entry)]);

        let update = prepare_hook_disable(&root, "example", &hooks).unwrap();

        let generated = update.generated.as_deref().unwrap();
        assert!(generated.contains("\"keep\""));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_keeps_user_commands_in_a_mixed_handler() {
        let root = fixture_root();
        let entry = adapted_entry(&root, "activate.js");
        let plugin_root = root.join(".crowded/plugins/example");
        let user_same_script = format!("node \"{}/hooks/activate.js\"", plugin_root.display());
        let user_other_script = format!("node \"{}/hooks/other.js\"", plugin_root.display());
        let mut mixed = entry.clone();
        mixed["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "command", "command": user_same_script}));
        mixed["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "command", "command": user_other_script}));
        write_hooks(
            &root,
            &serde_json::json!({"hooks": {"SessionStart": [mixed]}}),
        );
        let hooks = recorded(".claude/settings.local.json", &[("SessionStart", entry)]);

        let update = prepare_hook_disable(&root, "example", &hooks).unwrap();

        let generated: Value = serde_json::from_str(update.generated.as_deref().unwrap()).unwrap();
        let remaining = generated["hooks"]["SessionStart"][0]["hooks"]
            .as_array()
            .expect("the mixed handler keeps its user commands");
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0]["command"], user_same_script);
        assert_eq!(remaining[1]["command"], user_other_script);
        assert!(
            !generated.to_string().contains("CLAUDE_PLUGIN_ROOT="),
            "the owned command is removed"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disable_skips_a_missing_hook_and_removes_the_rest() {
        let root = fixture_root();
        let start = adapted_entry(&root, "activate.js");
        let stop = adapted_entry(&root, "deactivate.js");
        // The SessionStart event still exists but holds only a user hook; the
        // recorded adapter hook there is already gone. Stop still holds ours.
        write_hooks(
            &root,
            &serde_json::json!({"hooks": {
                "SessionStart": [{"hooks": [{"type": "command", "command": "user-hook"}]}],
                "Stop": [stop.clone()]
            }}),
        );
        let hooks = recorded(
            ".claude/settings.local.json",
            &[("SessionStart", start), ("Stop", stop)],
        );

        let update = prepare_hook_disable(&root, "example", &hooks).unwrap();

        let generated: Value = serde_json::from_str(update.generated.as_deref().unwrap()).unwrap();
        assert_eq!(
            generated["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "user-hook"
        );
        assert!(generated["hooks"].get("Stop").is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
