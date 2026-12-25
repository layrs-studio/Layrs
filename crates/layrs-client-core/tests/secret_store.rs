//! The credential store of a Linux user, in sessions made for the test: never
//! the keyring or the configuration of whoever runs it.
#![cfg(target_os = "linux")]
#[path = "temp_dir/mod.rs"]
mod temp_dir;

use layrs_client_core::secret_store::{OsSecretStore, SecretStore};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use temp_dir::TempDir;

const DEVICE: &str = "fixture";
const TOKEN: &str = "fixture-token";
/// Set in the private session, to the folder of the test.
const SESSION: &str = "LAYRS_TEST_SECRET_SESSION";
/// What the private session does, when the test has several.
const STEP: &str = "LAYRS_TEST_SECRET_STEP";

/// Runs the test `name` again in a session of its own, which writes in `home`.
fn run_in(home: &TempDir, name: &str, step: &str, mut session: Command) {
    fs::set_permissions(&home.0, fs::Permissions::from_mode(0o700)).unwrap();
    let status = session
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--include-ignored", "--nocapture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &home.0)
        .env("XDG_RUNTIME_DIR", &home.0)
        .env(SESSION, &home.0)
        .env(STEP, step)
        .status()
        .expect("start a private session");
    assert!(status.success(), "{name} failed in its private session");
}

fn token_files(home: &Path) -> Vec<PathBuf> {
    fs::read_dir(home.join(".config/layrs/credentials"))
        .map(|files| files.map(|file| file.unwrap().path()).collect())
        .unwrap_or_default()
}

#[test]
fn a_session_without_a_keyring_keeps_the_token_in_a_private_file() {
    let Some(home) = std::env::var_os(SESSION).map(PathBuf::from) else {
        return run_in(
            &TempDir::new("secret-store"),
            "a_session_without_a_keyring_keeps_the_token_in_a_private_file",
            "",
            Command::new("env"),
        );
    };
    let store = OsSecretStore::new();
    store.set_token(DEVICE, TOKEN).unwrap();
    assert_eq!(store.get_token(DEVICE).unwrap().as_deref(), Some(TOKEN));

    let files = token_files(&home);
    assert_eq!(files.len(), 1);
    let status = store.status(DEVICE);
    assert!(status.available);
    assert_eq!(status.provider, "private-file");
    assert!(status.message.contains("NOT ENCRYPTED"));
    assert!(status.message.contains(files[0].to_str().unwrap()));

    store.delete_token(DEVICE).unwrap();
    assert_eq!(store.get_token(DEVICE).unwrap(), None);
    assert_eq!(fs::read(&files[0]).unwrap(), b"");
}

#[test]
#[ignore = "needs dbus-run-session, dbus-send, gnome-keyring-daemon and libsecret"]
fn a_keyring_takes_the_token_over_and_never_leaves_it_in_clear() {
    let Some(home) = std::env::var_os(SESSION).map(PathBuf::from) else {
        let home = TempDir::new("secret-store");
        return run_in(
            &home,
            "a_keyring_takes_the_token_over_and_never_leaves_it_in_clear",
            "",
            bus_session(&home),
        );
    };
    let store = OsSecretStore::new();
    store
        .set_token(DEVICE, "signed in without a keyring")
        .unwrap();
    assert_eq!(token_files(&home).len(), 1);

    let keyring = unlocked_keyring(&store);
    assert_eq!(
        store.get_token(DEVICE).unwrap().as_deref(),
        Some("signed in without a keyring")
    );
    store.set_token(DEVICE, TOKEN).unwrap();
    assert!(token_files(&home).is_empty());
    assert_eq!(store.get_token(DEVICE).unwrap().as_deref(), Some(TOKEN));
    assert_eq!(store.status(DEVICE).provider, "secret-service");

    lock_keyring();
    let error = store.set_token(DEVICE, "another token").unwrap_err();
    let error = error.to_string();
    assert!(error.contains("OS credential store unavailable"), "{error}");
    assert!(!error.contains("another token"), "{error}");
    assert!(token_files(&home).is_empty());

    stop(keyring);
}

#[test]
#[ignore = "needs dbus-run-session, gnome-keyring-daemon and libsecret"]
fn a_sign_out_without_the_keyring_holds_in_the_next_desktop_session() {
    let store = OsSecretStore::new();
    let Ok(step) = std::env::var(STEP) else {
        let home = TempDir::new("secret-store");
        for (step, session) in [
            ("sign in", bus_session(&home)),
            ("sign out", Command::new("env")),
            ("come back", bus_session(&home)),
        ] {
            let name = "a_sign_out_without_the_keyring_holds_in_the_next_desktop_session";
            run_in(&home, name, step, session);
        }
        return;
    };
    if step == "sign out" {
        return store.delete_token(DEVICE).unwrap();
    }
    let keyring = unlocked_keyring(&store);
    if step == "sign in" {
        store.set_token(DEVICE, TOKEN).unwrap();
    } else {
        assert_eq!(store.get_token(DEVICE).unwrap(), None);
        assert_eq!(store.status(DEVICE).provider, "secret-service");
    }
    stop(keyring);
}

/// A session on a bus that starts no service: the keyring appears when the
/// test says.
fn bus_session(home: &TempDir) -> Command {
    let bus = home.0.join("bus.conf");
    fs::write(
        &bus,
        format!(
            "<busconfig><type>session</type><listen>unix:dir={}</listen>\
             <policy context=\"default\"><allow send_destination=\"*\"/>\
             <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            home.0.display()
        ),
    )
    .unwrap();
    let mut session = Command::new("dbus-run-session");
    session.arg("--config-file").arg(bus).arg("--");
    session
}

fn stop(mut keyring: Child) {
    keyring.kill().unwrap();
    keyring.wait().unwrap();
}

/// A keyring that answers on the bus of this session.
fn unlocked_keyring(store: &OsSecretStore) -> Child {
    let mut keyring = Command::new("gnome-keyring-daemon")
        .args(["--foreground", "--unlock", "--components=secrets"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let password = keyring.stdin.take();
    password.unwrap().write_all(b"fixture").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    // Asks about another device, so that nothing asks for the tested token.
    while store.status("no token").provider != "secret-service" {
        assert!(Instant::now() < deadline, "the keyring did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    keyring
}

fn lock_keyring() {
    let status = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.secrets",
            "/org/freedesktop/secrets",
            "org.freedesktop.Secret.Service.Lock",
            "array:objpath:/org/freedesktop/secrets/collection/login",
        ])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}
