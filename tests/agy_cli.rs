//! Drive the shipped parser and spawn path with two fake identities. No
//! process in these tests has access to an agy binary on the real PATH.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Sandbox(TempDir);

impl Sandbox {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("agy");
        fs::write(&bin, r#"#!/bin/sh
set -eu
if [ "$HOME" != "$NATIVE" ]; then
    test "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" = true
    test "$GEMINI_HOME" = "$HOME/.gemini"
    test -z "${GEMINI_API_KEY-}${GOOGLE_APPLICATION_CREDENTIALS-}${AGY_ADC_AUTH-}${ANTIGRAVITY_APP_DATA_DIR-}${CODEX_ACCESS_TOKEN-}"
fi
case "$1" in
    --version) echo "${FAKE_VERSION-1.5.32}" ;;
    login)
        if [ "${2-}" = --status ]; then
            test -f "$HOME/session"
        else
            test "$HOME" != "$NATIVE"
            echo "${2-browser}" > "$HOME/session"
            exit "${LOGIN_EXIT-0}"
        fi ;;
    logout) /bin/rm "$HOME/session" ;;
    usage)
        test -f "$HOME/session"
        echo '{"response":"private", "command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.25,"reset_time":"2026-12-18T04:00:00Z"},{"window":"weekly","remaining_fraction":1}]}]}}}' ;;
    *) printf '%s\n' "$HOME" "$@"; exit 17 ;;
esac
"#).unwrap();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.path().join("session"), "original").unwrap();
        Self(dir)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clauth"));
        cmd.env_clear()
            .env("PATH", self.0.path())
            .env("HOME", self.0.path())
            .env("NATIVE", self.0.path())
            .env("GEMINI_API_KEY", "wrong")
            .env("GOOGLE_APPLICATION_CREDENTIALS", "wrong")
            .env("ANTIGRAVITY_APP_DATA_DIR", "wrong")
            .env("AGY_ADC_AUTH", "true")
            .env("CODEX_ACCESS_TOKEN", "wrong")
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str], code: i32) -> Output {
        let out = self.cmd(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.run(args, 0).stdout).unwrap()
    }
}

#[test]
fn agy_switch_and_one_shot_launch_stay_in_their_own_homes() {
    let s = Sandbox::new();
    let list = ["agy", "list", "--json"];
    assert_eq!(
        s.json(&list),
        json!({"active":"default","profiles":["default"]})
    );
    assert!(!s.0.path().join(".clauth").exists());
    s.run(&["login", "Work", "--agy", "--new"], 0);
    s.run(&["gemini", "login", "personal", "--no-browser"], 0);
    s.run(&["login", "WORK", "--agy", "--new"], 1);
    assert_eq!(
        s.json(&list),
        json!({"active":"default","profiles":["default","personal","work"]})
    );
    s.run(&["switch", "agy:WORK"], 0);
    let home = s.0.path().join(".clauth/agy/homes");
    let work = home.join("work");
    assert_eq!(work.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(
        fs::read_to_string(home.join("personal/session")).unwrap(),
        "--no-browser\n"
    );
    let launched = s.run(&["agy", "start", "--", "-p", "hello world"], 17);
    assert_eq!(
        String::from_utf8(launched.stdout).unwrap(),
        format!("{}\n-p\nhello world\n", work.display())
    );
    let other = s.run(&["start", "agy:personal", "--model", "neon"], 17);
    assert_eq!(
        String::from_utf8(other.stdout).unwrap(),
        format!("{}\n--model\nneon\n", home.join("personal").display())
    );
    assert_eq!(s.json(&list)["active"], "work");
    let table = s.run(&["list"], 0);
    assert!(
        String::from_utf8(table.stdout)
            .unwrap()
            .contains("* agy:work")
    );
    s.run(&["agy", "logout", "work"], 0);
    s.run(&["agy", "switch", "work"], 1);
    s.run(&["agy"], 1);
    assert_eq!(s.json(&list)["active"], "work");
    s.run(&["agy", "switch", "default"], 0);
    assert_eq!(s.json(&list)["active"], "default");
    assert_eq!(
        fs::read_to_string(s.0.path().join("session")).unwrap(),
        "original"
    );
}

#[test]
fn agy_quota_for_ccsbar_is_read_only_and_omits_unrelated_output() {
    let s = Sandbox::new();
    s.run(&["login", "work", "--gemini"], 0);
    let value = s.json(&["agy", "usage", "work", "--json"]);
    assert_eq!(
        value,
        json!({"groups":[{"name":"Gemini Models","buckets":[
        {"window":"5h","remaining_fraction":0.25,"reset_time":"2026-12-18T04:00:00Z"},
        {"window":"weekly","remaining_fraction":1.0}]}]})
    );
    assert_eq!(s.json(&["agy", "list", "--json"])["active"], "default");
}

#[test]
fn agy_failed_login_never_registers_and_can_be_recovered() {
    let s = Sandbox::new();
    let login = ["agy", "login", "work"];
    assert!(
        !s.cmd(&login)
            .env("LOGIN_EXIT", "1")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        s.json(&["agy", "list", "--json"])["profiles"],
        json!(["default"])
    );
    s.run(&login, 1);
    s.run(&["agy", "switch", "work"], 1);
    s.run(&["agy", "logout", "work"], 0);
    s.run(&login, 0);
    let home = s.0.path().join(".clauth/agy/homes/work");
    let lease = fs::File::open(home.join(".lock")).unwrap();
    lease.lock_shared().unwrap();
    s.run(&["agy", "logout", "work"], 1);
    s.run(&["agy", "start", "--profile", "work", "--", "logout"], 1);
    assert!(home.join("session").exists());
}

#[test]
fn agy_refuses_unsafe_homes_native_auth_and_mixed_login_modes() {
    let s = Sandbox::new();
    for name in ["../escape", "default", "DEFAULT", "foo/bar", ""] {
        s.run(&["agy", "login", name], 1);
    }
    s.run(&["agy", "logout", "default"], 1);
    s.run(&["start", "agy:default", "--", "logout"], 1);
    s.run(&["agy", "start", "--", "--model", "neon", "logout"], 1);
    s.run(&["login", "profile", "--agy", "--codex"], 2);
    s.run(&["login", "profile", "--agy", "--api-key", "wrong"], 2);
    let old = s
        .cmd(&["agy", "login", "work"])
        .env("FAKE_VERSION", "1.5.15")
        .output()
        .unwrap();
    assert!(!old.status.success());
    let homes = s.0.path().join(".clauth/agy/homes");
    assert!(!homes.join("work/session").exists());
    symlink(s.0.path(), homes.join("escape")).unwrap();
    s.run(&["agy", "login", "escape"], 1);
    assert_eq!(
        fs::read_to_string(s.0.path().join("session")).unwrap(),
        "original"
    );
}
