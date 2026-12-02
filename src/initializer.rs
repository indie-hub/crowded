//! Idempotent project bootstrap from `crowded.toml`.

use std::{
    collections::HashSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{
    command::ResolvedCommand,
    config::{RoomFile, SetupConfig, load_room_file, validate_room_file},
    plugins, toolbox,
};

const CONFIG_FILE: &str = "crowded.toml";
const MARKER_DIRECTORY: &str = ".crowded/init";
const RUNTIME_IGNORE: &str = "/.crowded/";
const STARTER_CONFIG: &str = r#"[[rooms]]
name = "Claude"
command = "claude"
vendor = "anthropic"
transport = "raw"
allow_control = true

[[rooms]]
name = "Codex"
command = "codex"
vendor = "openai"
transport = "raw"
allow_control = true

[[plugin]]
name = "code4me-ntg"
source = "https://github.com/indie-hub/code4me-ntg.git"
ref = "dbc7945c6f75ea3aa51077f0fd50c449a987625d"
adapters = true

[[plugin]]
name = "ponytail"
source = "https://github.com/DietrichGebert/ponytail.git"
ref = "96608e078b2d5ea607c5c3b8b5a54d1c1fba6846"
adapters = true

# The v2.2.4 tag ships the built plugin under plugins/claude-code/ (with
# SHA256SUMS). The adapters follow its marketplaces there for the Claude and
# Codex hooks and link its opencode/plugin.js as the OpenCode plugin, which
# registers the ctx tools itself.
[[plugin]]
name = "context-mode"
source = "https://github.com/mksglu/context-mode.git"
ref = "v2.2.4"
adapters = true

# Shared, pinned tools. `npx` caches lightweight runners. Basic Memory and CCC
# are installed once as user tools because they are persistent services.

[[mcp]]
name = "ccc"
command = "ccc"
args = ["mcp"]

[[mcp]]
name = "codegraph"
command = "npx"
args = ["-y", "@colbymchenry/codegraph@1.5.0", "serve", "--mcp"]

[[mcp]]
name = "basic-memory"
command = "basic-memory"
args = ["mcp", "--project", __BASIC_MEMORY_PROJECT__]

# Context Mode v2's server needs the agent id, pinned to the plugin's tag.
# Each name must match the tool prefix its hooks check (Codex:
# mcp__context_mode__, Claude: mcp__plugin_context-mode_context-mode__), or
# the hooks, including the ctx_execute security check, never fire.
# OpenCode gets the tools from the linked plugin, so it has no MCP entry.
[[mcp]]
name = "context-mode"
command = "npx"
args = ["-y", "context-mode@2.2.4", "server", "--agent", "codex"]
clients = ["codex"]

[[mcp]]
name = "plugin_context-mode_context-mode"
command = "npx"
args = ["-y", "context-mode@2.2.4", "server", "--agent", "claude-code"]
clients = ["claude"]

# Setup commands run once, in order. CCC asks you to choose its embedding model
# the first time and its local model dependencies can download several GB.

[[setup]]
name = "basic-memory-install"
command = "uv"
args = ["tool", "install", "--upgrade", "basic-memory==0.22.1"]
provides = "basic-memory"

[[setup]]
name = "basic-memory-project"
command = "basic-memory"
args = ["project", "add", __BASIC_MEMORY_PROJECT__, "basic-memory", "--local"]

[[setup]]
name = "codegraph-init"
command = "npx"
args = ["-y", "@colbymchenry/codegraph@1.5.0", "init", "."]

[[setup]]
name = "ccc-install"
command = "uv"
args = ["tool", "install", "--upgrade", "--with", "mcp<2", "cocoindex-code[full]==0.2.39"]
provides = "ccc"

[[setup]]
name = "ccc-init"
# Without --force, ccc refuses when a parent directory is a project, and
# container repos nest projects. An already-initialised project is a no-op.
command = "ccc"
args = ["init", "--force"]

[[setup]]
name = "ccc-index"
command = "ccc"
args = ["index"]
"#;

pub(crate) fn command() -> Result<(), Box<dyn std::error::Error>> {
    if env::args().nth(2).is_some() {
        return Err(invalid_input("usage: crowded init (no additional arguments)").into());
    }
    run_at(&env::current_dir()?)?;
    Ok(())
}

fn run_at(root: &Path) -> io::Result<()> {
    let config_path = root.join(CONFIG_FILE);
    if !config_path.try_exists()? {
        ensure_runtime_ignored(root)?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&config_path)?
            .write_all(starter_config(root).as_bytes())?;
        println!(
            "created {CONFIG_FILE} and ensured {RUNTIME_IGNORE} is ignored; edit the config, then run `crowded init` again"
        );
        return Ok(());
    }

    let config = load_room_file(&config_path)?;
    validate(&config)?;
    let mut pending = Vec::new();
    for setup in &config.setup {
        if !setup_is_complete(root, &setup.name)? {
            pending.push(setup);
        }
    }
    ensure_runtime_ignored(root)?;

    let mut installed = 0;
    let mut adapters_enabled = 0;
    for plugin in &config.plugins {
        if plugins::ensure_installed(
            root,
            &plugin.name,
            &plugin.source,
            plugin.reference.as_deref(),
        )? {
            installed += 1;
            println!("installed plugin `{}`", plugin.name);
        } else {
            println!("plugin `{}` already installed", plugin.name);
        }
        if plugin.adapters {
            if plugins::ensure_adapters_enabled(root, &plugin.name)? {
                adapters_enabled += 1;
                println!("enabled plugin `{}` vendor adapters", plugin.name);
            } else {
                println!("plugin `{}` vendor adapters already enabled", plugin.name);
            }
        }
    }

    for line in plugins::opencode_notices(root)? {
        println!("{line}");
    }

    let synced = if toolbox::native_files_are_active_at(root)? {
        println!("native toolbox already synced");
        0
    } else {
        let files = toolbox::sync(root)?;
        for path in &files {
            println!("synced {}", path.display());
        }
        files.len()
    };

    if !pending.is_empty() {
        let directory = root.join(MARKER_DIRECTORY);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(invalid_input(format!(
                    "{} must be a regular directory",
                    directory.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&directory)?;
            }
            Err(error) => return Err(error),
        }
    }
    let mut setups_run = 0;
    let mut setups_satisfied = 0;
    for setup in &pending {
        validate_setup_cwd(root, setup)?;
        if let Some(provided) = setup.provides.as_deref()
            && command_is_available(provided, &setup_cwd(root, setup))
        {
            mark_setup_complete(root, &setup.name)?;
            setups_satisfied += 1;
            println!("setup `{}` already satisfied by `{provided}`", setup.name);
            continue;
        }
        // Earlier actions may install an executable consumed by a later one.
        preflight_setup(root, setup)?;
        run_setup(root, setup)?;
        mark_setup_complete(root, &setup.name)?;
        setups_run += 1;
        println!("completed setup `{}`", setup.name);
    }

    println!(
        "Crowded initialized: {installed} plugin(s) installed, {adapters_enabled} plugin adapter(s) enabled, {synced} native file(s) synced, {setups_run} setup action(s) run, {setups_satisfied} already satisfied"
    );
    Ok(())
}

fn starter_config(root: &Path) -> String {
    let workspace = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace");
    let project = toml::Value::String(format!("crowded-{workspace}")).to_string();
    STARTER_CONFIG.replace("__BASIC_MEMORY_PROJECT__", &project)
}

pub(crate) fn validate(config: &RoomFile) -> io::Result<()> {
    validate_room_file(config)?;

    let mut plugins = HashSet::new();
    for plugin in &config.plugins {
        plugins::validate_install_request(
            &plugin.name,
            &plugin.source,
            plugin.reference.as_deref(),
        )?;
        if !plugins.insert(&plugin.name) {
            return Err(invalid_input(format!(
                "duplicate plugin declaration: {}",
                plugin.name
            )));
        }
    }

    let mut setups = HashSet::new();
    for setup in &config.setup {
        plugins::validate_name("setup", &setup.name)?;
        if setup.command.trim().is_empty() || setup.command.chars().any(char::is_control) {
            return Err(invalid_input(format!(
                "setup `{}` command cannot be empty or contain control characters",
                setup.name
            )));
        }
        if setup.provides.as_ref().is_some_and(|provided| {
            provided.trim().is_empty() || provided.chars().any(char::is_control)
        }) {
            return Err(invalid_input(format!(
                "setup `{}` provides command cannot be empty or contain control characters",
                setup.name
            )));
        }
        if setup
            .args
            .iter()
            .any(|argument| argument.chars().any(char::is_control))
            || setup
                .cwd
                .as_ref()
                .is_some_and(|cwd| cwd.to_string_lossy().chars().any(char::is_control))
        {
            return Err(invalid_input(format!(
                "setup `{}` arguments and cwd cannot contain control characters",
                setup.name
            )));
        }
        if !setups.insert(&setup.name) {
            return Err(invalid_input(format!(
                "duplicate setup declaration: {}",
                setup.name
            )));
        }
    }
    Ok(())
}

fn preflight_setup(root: &Path, setup: &SetupConfig) -> io::Result<()> {
    validate_setup_cwd(root, setup)?;
    let cwd = setup_cwd(root, setup);
    ResolvedCommand::resolve(OsStr::new(&setup.command), &[], &cwd).map_err(|error| {
        io::Error::new(error.kind(), format!("setup `{}`: {error}", setup.name))
    })?;
    Ok(())
}

fn validate_setup_cwd(root: &Path, setup: &SetupConfig) -> io::Result<()> {
    let cwd = setup_cwd(root, setup);
    if !cwd.is_dir() {
        return Err(invalid_input(format!(
            "setup `{}` working directory does not exist: {}",
            setup.name,
            cwd.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn command_is_available(command: &str, cwd: &Path) -> bool {
    ResolvedCommand::resolve(OsStr::new(command), &[], cwd).is_ok()
}

#[cfg(not(windows))]
fn command_is_available(command: &str, cwd: &Path) -> bool {
    let command = Path::new(command);
    if command.components().count() > 1 {
        return if command.is_absolute() {
            command.is_file()
        } else {
            cwd.join(command).is_file()
        };
    }
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|directory| directory.join(command).is_file())
    })
}

fn run_setup(root: &Path, setup: &SetupConfig) -> io::Result<()> {
    let cwd = setup_cwd(root, setup);
    let args: Vec<OsString> = setup.args.iter().map(OsString::from).collect();
    let mut command = ResolvedCommand::resolve(OsStr::new(&setup.command), &args, &cwd)?.standard();
    command.current_dir(cwd);
    println!("running setup `{}`: {command:?}", setup.name);
    let status = command.status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "setup `{}` failed with {status}",
            setup.name
        )));
    }
    Ok(())
}

fn setup_cwd(root: &Path, setup: &SetupConfig) -> PathBuf {
    match &setup.cwd {
        Some(cwd) if cwd.is_absolute() => cwd.clone(),
        Some(cwd) => root.join(cwd),
        None => root.to_path_buf(),
    }
}

fn marker(root: &Path, name: &str) -> PathBuf {
    root.join(MARKER_DIRECTORY).join(format!("{name}.done"))
}

fn mark_setup_complete(root: &Path, name: &str) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker(root, name))?
        .write_all(b"complete\n")
}

fn setup_is_complete(root: &Path, name: &str) -> io::Result<bool> {
    let path = marker(root, name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(
            invalid_input(format!("{} must be a regular file", path.display())),
        ),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn ensure_runtime_ignored(root: &Path) -> io::Result<()> {
    let path = root.join(".gitignore");
    let existing = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(invalid_input(format!(
                "{} must be a regular file",
                path.display()
            )));
        }
        Ok(_) => fs::read_to_string(&path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    if existing
        .lines()
        .any(|line| matches!(line.trim(), ".crowded/" | "/.crowded/"))
    {
        return Ok(());
    }

    let mut output = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        output.write_all(b"\n")?;
    }
    output.write_all(format!("# Crowded runtime\n{RUNTIME_IGNORE}\n").as_bytes())
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    #[cfg_attr(
        windows,
        ignore = "fixture setup commands use /bin/sh, absent on Windows"
    )]
    fn init_creates_then_applies_config_once() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("crowded-init-test-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();

        run_at(&root).unwrap();
        assert!(root.join(CONFIG_FILE).is_file());
        let starter = load_room_file(&root.join(CONFIG_FILE)).unwrap();
        validate(&starter).unwrap();
        assert_eq!(starter.plugins.len(), 3);
        assert!(
            starter
                .plugins
                .iter()
                .any(|plugin| { plugin.name == "code4me-ntg" && plugin.adapters })
        );
        let code4me = starter
            .plugins
            .iter()
            .find(|plugin| plugin.name == "code4me-ntg")
            .unwrap();
        assert_eq!(
            code4me.reference.as_deref(),
            Some("dbc7945c6f75ea3aa51077f0fd50c449a987625d")
        );
        let ponytail = starter
            .plugins
            .iter()
            .find(|plugin| plugin.name == "ponytail")
            .unwrap();
        assert_eq!(
            ponytail.reference.as_deref(),
            Some("96608e078b2d5ea607c5c3b8b5a54d1c1fba6846")
        );
        assert!(ponytail.adapters);
        let context_mode_plugin = starter
            .plugins
            .iter()
            .find(|plugin| plugin.name == "context-mode")
            .unwrap();
        assert_eq!(context_mode_plugin.reference.as_deref(), Some("v2.2.4"));
        assert!(context_mode_plugin.adapters);
        // The linked OpenCode plugin registers the ctx tools; declaring the
        // package as well would load them twice.
        assert!(starter.opencode_plugins.is_empty());
        // The names match the tool prefixes the plugin's Codex and Claude
        // hooks check; the server is pinned to the plugin's tag.
        for (name, agent, client) in [
            ("context-mode", "codex", crate::config::McpClient::Codex),
            (
                "plugin_context-mode_context-mode",
                "claude-code",
                crate::config::McpClient::Claude,
            ),
        ] {
            let server = starter
                .mcp_servers
                .iter()
                .find(|server| server.name == name)
                .unwrap();
            assert_eq!(server.command.as_deref(), Some("npx"));
            assert_eq!(
                server.args,
                ["-y", "context-mode@2.2.4", "server", "--agent", agent]
            );
            assert_eq!(server.clients, [client]);
        }
        let claude: serde_json::Value =
            serde_json::from_str(&crate::config::claude_mcp_config(&starter.mcp_servers).unwrap())
                .unwrap();
        assert!(claude["mcpServers"]["plugin_context-mode_context-mode"].is_object());
        assert_eq!(starter.mcp_servers.len(), 5);
        assert_eq!(starter.setup.len(), 6);
        assert!(starter.setup.iter().any(|setup| {
            setup.name == "ccc-install"
                && setup.provides.as_deref() == Some("ccc")
                && setup.args.iter().any(|arg| arg == "mcp<2")
        }));
        assert!(
            fs::read_to_string(root.join(".gitignore"))
                .unwrap()
                .contains(RUNTIME_IGNORE)
        );
        assert!(!root.join(MARKER_DIRECTORY).exists());

        fs::write(
            root.join(CONFIG_FILE),
            r#"[[rooms]]
command = "/bin/sh"
transport = "shell"

[[rooms]]
command = "/bin/sh"
transport = "shell"

[[setup]]
name = "make-tool"
command = "/bin/sh"
args = ["-c", "cp /usr/bin/true generated-tool && chmod +x generated-tool"]

[[setup]]
name = "use-tool"
command = "./generated-tool"

[[setup]]
name = "skip-installed-tool"
command = "/bin/false"
provides = "./generated-tool"
"#,
        )
        .unwrap();
        run_at(&root).unwrap();
        assert!(marker(&root, "make-tool").is_file());
        assert!(marker(&root, "use-tool").is_file());
        assert!(marker(&root, "skip-installed-tool").is_file());
        run_at(&root).unwrap();
        assert_eq!(
            fs::read_to_string(root.join(".gitignore"))
                .unwrap()
                .matches(RUNTIME_IGNORE)
                .count(),
            1
        );

        fs::remove_dir_all(root).unwrap();
    }
}
