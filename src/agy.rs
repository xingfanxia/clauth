//! Antigravity owns sign-in, refresh and sign-out. The native login is
//! "default". Other profiles get a private HOME and agy's file backend:
//! GEMINI_HOME alone still finds the shared macOS Keychain login.
//! Keep this roster separate from the daemon's Claude and Codex chains.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use crate::out::outln;
use crate::profile::{atomic_write_600, clauth_dir, mkdir_700, open_state_file};
use crate::start::run_supervised;

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Sign in to a named Gemini profile without changing the selection
    Login {
        name: String,
        /// Refuse an existing profile.
        #[arg(long)]
        new: bool,
        /// Print a sign-in link and paste the code in this terminal.
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out of a named profile, retaining its settings and conversations
    Logout { name: String },
    /// List profiles without contacting Google. A star marks the selection
    List {
        #[arg(long)]
        json: bool,
    },
    /// Select a profile for future clauth agy launches (default = normal agy)
    Switch { name: String },
    /// Check the native sign-in status of a profile or the selected account
    Status { name: Option<String> },
    /// Show each model group's remaining quota and reset times
    Usage {
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Launch the selected account, or override it for one session
    ///
    /// Example: clauth agy start --profile work -- --model MODEL -p "hi"
    Start {
        #[arg(long)]
        profile: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

const DEFAULT: &str = "default";
const REGISTERED: &str = ".registered";
const MISSING: &str = "could not run agy. Install Antigravity CLI and check your PATH";

fn root() -> Result<PathBuf> {
    Ok(clauth_dir()?.join("agy"))
}

fn canonical(raw: &str) -> Result<String> {
    Ok(crate::actions::validate_new_name_chars(raw)?.to_ascii_lowercase())
}

fn active() -> Result<String> {
    let path = root()?.join("active");
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(DEFAULT.into()),
        Ok(meta) if meta.is_file() => {
            let value = crate::profile::read_capped_file(&path, 256)
                .map_err(|_| anyhow::anyhow!("cannot read agy selection"))?;
            canonical(&value)
        }
        _ => bail!("cannot read agy selection. Run clauth agy switch <name>"),
    }
}

#[derive(Serialize)]
struct Roster {
    active: String,
    profiles: Vec<String>,
}

fn registered(home: &Path) -> Result<bool> {
    match home.join(REGISTERED).symlink_metadata() {
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn roster() -> Result<Roster> {
    let mut profiles = vec![DEFAULT.to_owned()];
    match fs::read_dir(root()?.join("homes")) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name != DEFAULT
                    && canonical(&name).as_ref().ok() == Some(&name)
                    && entry.file_type()?.is_dir()
                    && registered(&entry.path())?
                {
                    profiles.push(name);
                }
            }
            profiles[1..].sort();
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let active = active()?;
    ensure!(
        profiles.contains(&active),
        "selected agy profile is missing. Run clauth agy switch <name>"
    );
    Ok(Roster { active, profiles })
}

impl Roster {
    fn table(&self) -> String {
        let mut table = String::from("  GEMINI (agy)\n");
        for name in &self.profiles {
            let mark = if name == &self.active { '*' } else { ' ' };
            table.push_str(&format!("{mark} agy:{name}\n"));
        }
        table
    }
}

/// Keep plain 'list' unchanged for installations that have never used agy.
pub(crate) fn list_section() -> Result<String> {
    if !root()?.try_exists()? {
        return Ok(String::new());
    }
    Ok(roster()?.table())
}

fn private_dir(path: &Path, create: bool) -> Result<()> {
    if create {
        mkdir_700(path)?;
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir(),
        "expected a private directory at {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "unsafe permissions on {} (expected 0700)",
            path.display()
        );
    }
    Ok(())
}

struct Account {
    name: String,
    home: Option<PathBuf>,
    // Login/logout must not replace an account while a launched agy is using it.
    _lease: Option<File>,
}

impl Account {
    fn open(raw: Option<&str>, create: bool, exclusive: bool) -> Result<Self> {
        let name = raw.map(canonical).unwrap_or_else(active)?;
        if name == DEFAULT {
            ensure!(
                !exclusive,
                "default is your native account. Use agy login or agy logout directly"
            );
            return Ok(Self {
                name,
                home: None,
                _lease: None,
            });
        }
        let root = root()?;
        let homes = root.join("homes");
        let home = homes.join(&name);
        if !create && !home.try_exists()? {
            bail!("unknown agy profile '{name}'. Run clauth agy login {name}");
        }
        for dir in [&root, &homes, &home] {
            private_dir(dir, create)?;
        }
        let gemini = home.join(".gemini");
        private_dir(&gemini, create)?;
        let lease = open_state_file(&home.join(".lock"))?;
        let lock = if exclusive {
            lease.try_lock()
        } else {
            lease.try_lock_shared()
        };
        lock.with_context(|| format!("agy profile '{name}' is busy"))?;
        if !exclusive && !registered(&home)? {
            bail!("incomplete agy login. Run clauth agy login {name}");
        }
        let account = Self {
            name,
            home: Some(home),
            _lease: Some(lease),
        };
        // Older agy builds silently ignore the file backend switch.
        let version = account.probe(&["--version"], 5)?;
        let parsed = crate::update::parse_version(String::from_utf8_lossy(&version.stdout).trim());
        ensure!(
            version.status.success() && parsed >= Some((1, 5, 32)),
            "named Gemini accounts require agy 1.5.32 or later for private token storage"
        );
        Ok(account)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("agy");
        if let Some(home) = &self.home {
            crate::runtime::scrub_profile_env(&mut cmd, &[]);
            for (key, _) in std::env::vars_os() {
                let Some(key) = key.to_str() else { continue };
                if key.starts_with("AGY_")
                    || key.starts_with("ANTIGRAVITY_")
                    || key.starts_with("GEMINI_")
                    || key.starts_with("GOOGLE_")
                    || key.starts_with("CLOUDSDK_")
                    || key.starts_with("XDG_")
                    || matches!(
                        key,
                        "GCLOUD_PROJECT"
                            | "CODEX_HOME"
                            | "CODEX_API_KEY"
                            | "CODEX_ACCESS_TOKEN"
                            | "OPENAI_API_KEY"
                            | "CLAUDE_CONFIG_DIR"
                    )
                {
                    cmd.env_remove(key);
                }
            }
            cmd.env("HOME", home)
                .env("USERPROFILE", home)
                .env("GEMINI_HOME", home.join(".gemini"))
                .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        }
        cmd
    }

    fn probe(&self, args: &[&str], seconds: u64) -> Result<Output> {
        let child = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context(MISSING)?;
        crate::herdr::run_bounded(child, Duration::from_secs(seconds))
            .context("agy did not respond in time")
    }

    fn signed_in(&self) -> Result<bool> {
        match self.probe(&["login", "--status"], 10)?.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("agy could not check login status"),
        }
    }

    fn require_login(&self) -> Result<()> {
        if !self.signed_in()? {
            if self.home.is_none() {
                bail!("sign in with agy login first");
            }
            bail!("sign in with clauth agy login {} first", self.name);
        }
        Ok(())
    }
}

pub(crate) fn login(raw: &str, new: bool, no_browser: bool) -> Result<()> {
    let account = Account::open(Some(raw), true, true)?;
    let home = account
        .home
        .as_ref()
        .context("expected a managed agy profile")?;
    let exists = registered(home)?;
    ensure!(
        !(new && exists),
        "agy profile '{}' already exists",
        account.name
    );
    if account.signed_in()? {
        ensure!(
            exists,
            "an earlier login was interrupted. Run clauth agy logout {} before retrying",
            account.name, // recover only through an explicit sign-out
        );
        bail!(
            "already signed in. To change accounts, run clauth agy logout {} first",
            account.name
        );
    }
    let mut cmd = account.command();
    cmd.arg("login");
    if no_browser {
        cmd.arg("--no-browser");
    }
    ensure!(run_supervised(&mut cmd, MISSING)? == 0, "agy login failed");
    account.require_login()?;
    atomic_write_600(&home.join(REGISTERED), b"")?;
    outln!("Signed in. Run clauth start agy:{}", account.name);
    Ok(())
}

pub(crate) fn switch(raw: &str) -> Result<()> {
    let account = Account::open(Some(raw), false, false)?;
    account.require_login()?;
    let root = root()?;
    private_dir(&root, true)?;
    atomic_write_600(&root.join("active"), &account.name)?;
    outln!("Selected '{}' for future clauth agy launches", account.name);
    Ok(())
}

pub(crate) fn start(raw: Option<&str>, args: &[String], explain: bool) -> Result<()> {
    let account = Account::open(raw, false, false)?;
    if explain {
        outln!("agy:{}", account.name);
        return Ok(());
    }
    // Native auth verbs would otherwise bypass the exclusive lease and
    // the native-account guard. Prompt values are data, including "logout".
    let mut args_iter = args.iter();
    while let Some(arg) = args_iter.next() {
        match arg.as_str() {
            "login" | "logout" => bail!("use clauth agy {arg} <name> to manage sign-in"),
            "-p" | "--print" | "--prompt" | "-i" | "--prompt-interactive" => {
                args_iter.next();
            }
            _ => {}
        }
    }
    account.require_login()?;
    let code = run_supervised(account.command().args(args), MISSING)?;
    drop(account);
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct Quota {
    groups: Vec<Group>,
}

#[derive(Deserialize, Serialize)]
struct Group {
    name: String,
    buckets: Vec<Bucket>,
}

#[derive(Deserialize, Serialize)]
struct Bucket {
    window: String,
    remaining_fraction: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset_time: Option<String>,
}

// Keep the CLI's conversation, account metadata and free-form response out
// of the menu-bar contract. Fractions are remaining, never utilization.
fn usage_json(account: &Account) -> Result<()> {
    #[derive(Deserialize)]
    struct Envelope {
        command: Usage,
    }
    #[derive(Deserialize)]
    struct Usage {
        name: String,
        data: Quota,
    }
    let output = account.probe(&["usage", "--json"], 35)?;
    ensure!(
        output.status.success(),
        "agy usage failed. Check clauth agy status {}",
        account.name
    );
    let usage = serde_json::from_slice::<Envelope>(&output.stdout)
        .map_err(|_| anyhow::anyhow!("unrecognized agy usage response"))?
        .command;
    ensure!(
        usage.name == "usage"
            && usage
                .data
                .groups
                .iter()
                .flat_map(|g| &g.buckets)
                .all(|b| (0.0..=1.0).contains(&b.remaining_fraction)),
        "invalid agy quota data"
    );
    outln!("{}", serde_json::to_string(&usage.data)?);
    Ok(())
}

pub(crate) fn run(action: Option<Action>) -> Result<()> {
    match action {
        None => start(None, &[], false),
        Some(Action::Start { profile, args }) => start(profile.as_deref(), &args, false),
        Some(Action::Switch { name }) => switch(&name),
        Some(Action::Login {
            name,
            new,
            no_browser,
        }) => login(&name, new, no_browser),
        Some(Action::List { json }) => {
            let list = roster()?;
            if json {
                outln!("{}", serde_json::to_string(&list)?);
            } else {
                crate::out::out!("{}", list.table());
            }
            Ok(())
        }
        Some(Action::Logout { name }) => {
            let account = Account::open(Some(&name), false, true)?;
            ensure!(
                run_supervised(account.command().arg("logout"), MISSING)? == 0,
                "agy logout failed"
            );
            ensure!(
                !account.signed_in()?,
                "agy still reports a login after logout"
            );
            Ok(())
        }
        Some(Action::Status { name }) => {
            let account = Account::open(name.as_deref(), false, false)?;
            if !account
                .command()
                .args(["login", "--status"])
                .status()
                .context(MISSING)?
                .success()
            {
                return Err(crate::FailureReported.into());
            }
            Ok(())
        }
        Some(Action::Usage { name, json }) => {
            let account = Account::open(name.as_deref(), false, false)?;
            if json {
                return usage_json(&account);
            }
            if !account
                .command()
                .arg("usage")
                .status()
                .context(MISSING)?
                .success()
            {
                return Err(crate::FailureReported.into());
            }
            Ok(())
        }
    }
}
