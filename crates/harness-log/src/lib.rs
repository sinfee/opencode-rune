//! `HARNESS_OPEN_EXTERNAL_LOG`: a proof run records every external open here instead of making it
//! (a web or mail link, an app link, a reveal in the file manager, an Open in launch, Hex, the
//! system's microphone page), so a scripted run never opens anything on the person's desktop.
//! Off unless the app turned it on at launch ([`configure`]).

#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]

mod path;

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;

use path::{real_root, safe_log};
pub use path::{Recording, recording};

/// Where lines go once recording is on.
enum Target {
    /// A debug build or a headless run: the path as given.
    Anywhere(PathBuf),
    /// A harness window: the given path checked against the root's real path, resolved once at
    /// launch (`None` when it could not be: every line is dropped).
    Rooted { env: OsString, root: Option<PathBuf> },
}

static TARGET: OnceLock<Target> = OnceLock::new();
static SAID_NO_LOG: AtomicBool = AtomicBool::new(false);

/// Turns recording on for this process, once at launch, when the run asks for it
/// (`HARNESS_OPEN_EXTERNAL_LOG` set): `anywhere` for a debug build or a headless driver run, else
/// only with `root`, the folder a `--harness-writes` run roots every write under ([`recording`]).
pub fn configure(anywhere: bool, root: Option<&Path>) {
    let Some(env) = std::env::var_os("HARNESS_OPEN_EXTERNAL_LOG") else {
        return;
    };
    let Recording::On { log } = recording(Some(&env), anywhere, root) else {
        return;
    };
    if log.is_none() {
        say_no_log();
    }
    let target = if anywhere { Target::Anywhere(PathBuf::from(env)) } else { Target::Rooted { env, root: root.and_then(real_root) } };
    drop(TARGET.set(target));
}

/// Appends `{pid, kind, <fields>}` to the log and returns true, or returns false when recording
/// is off and the caller makes the real open. Once on, it stays on: the log's place is checked
/// again at every write against the root resolved at launch, so a link made inside the root, or
/// the root itself replaced by one, cannot carry a line out of it; with no safe place left the line
/// is dropped and still nothing opens.
pub fn record(kind: &str, fields: &[(&str, &str)]) -> bool {
    let Some(target) = TARGET.get() else {
        return false;
    };
    let log = match target {
        Target::Anywhere(log) => Some(log.clone()),
        Target::Rooted { env, root } => root.as_deref().and_then(|root| safe_log(Path::new(env), root)),
    };
    let Some(log) = log else {
        say_no_log();
        return true;
    };
    if let Some(parent) = log.parent() {
        drop(std::fs::create_dir_all(parent));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
        let mut entry = json!({ "pid": std::process::id(), "kind": kind });
        for (k, v) in fields {
            entry[*k] = json!(v);
        }
        // One write per line, so lines from several processes never interleave.
        drop(f.write_all(format!("{entry}\n").as_bytes()));
    }
    true
}

/// Opens `url` in the system's browser or mail app (`Tx::open_url`), or records it instead when
/// recording is on. Every external link in the app goes through here, so none can skip the record.
#[allow(clippy::disallowed_methods)]
pub fn open_url(tx: &mut rune::Tx, url: &str) -> bool {
    if browser_policy::local_only() {
        return false;
    }
    open_url_impl(tx, url)
}

/// 仅用于已在桌面原生对话框中确认的本次网页导航。
pub fn open_approved_web(tx: &mut rune::Tx, url: &str) -> bool {
    if browser_policy::local_only() || !browser_policy::is_safe_os_external_url(url) ||
        !matches!(url.split_once(':').map(|(scheme, _)| scheme), Some("http" | "https")) {
        return false;
    }
    open_url_impl(tx, url)
}

#[allow(clippy::disallowed_methods)]
fn open_url_impl(tx: &mut rune::Tx, url: &str) -> bool {
    if record("openExternal", &[("url", url)]) {
        return true;
    }
    #[cfg(windows)]
    if legacy_windows() && url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        return open_bundled_browser(url);
    }
    tx.open_url(url).is_ok()
}

/// 定制版在 Windows 10 1809 以前启用兼容路径。
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn legacy_windows() -> bool {
    use std::sync::OnceLock;

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetNtVersionNumbers(major: *mut u32, minor: *mut u32, build: *mut u32);
    }

    static LEGACY: OnceLock<bool> = OnceLock::new();
    *LEGACY.get_or_init(|| {
        if option_env!("OPENCODE_RUNE_BUILD_CHANNEL") != Some("win7-compact") {
            return false;
        }
        let (mut major, mut minor, mut build) = (0, 0, 0);
        // 三个参数均指向可写的 ULONG，高四位为系统构建类型。
        unsafe { RtlGetNtVersionNumbers(&mut major, &mut minor, &mut build) };
        (major, minor, build & 0x0fff_ffff) < (10, 0, 17763)
    })
}

#[cfg(windows)]
fn open_bundled_browser(url: &str) -> bool {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let Ok(exe) = std::env::current_exe() else { return false };
    let Some(root) = exe.parent() else { return false };
    let runtime = root.join("resources").join("win7");
    Command::new(runtime.join("node").join("node.exe"))
        .arg(runtime.join("browser").join("launch.cjs"))
        .arg(url)
        .env("NODE_SKIP_PLATFORM_CHECK", "1")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("WIN7_BROWSER_EXECUTABLE")
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Shows `path` in the file manager, or records it instead when recording is on. Every reveal in the
/// app goes through here, so none can skip the record; the browser engine links
/// `browser_policy::reveal_in_file_manager` itself, so the record cannot live there.
#[allow(clippy::disallowed_methods)]
pub fn reveal(path: &str) -> Result<browser_policy::VerifiedLocalPath, browser_policy::LocalPathError> {
    let verified = browser_policy::verify_local_path(path)?;
    if record("reveal", &[("path", &verified.path)]) {
        return Ok(verified);
    }
    browser_policy::reveal_in_file_manager(&verified.path)
}

fn say_no_log() {
    if !SAID_NO_LOG.swap(true, Ordering::Relaxed) {
        eprintln!("harness open log: recording is on but has no safe log path inside the run's root; external opens are dropped");
    }
}
