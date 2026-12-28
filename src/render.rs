//! Optional headless engines that the user installs: Lightpanda and Blood Browser.
//!
//! Some pages hold no text until their scripts run. Both engines run the scripts without a full
//! browser and print the finished HTML. Some sites refuse every identity of [`crate::transport`]
//! and accept the connection of Blood Browser, also when it runs no scripts.

use crate::{challenge, transport};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::{Child, Command};

/// Lightpanda, or `None` when it is off. `ANYFETCH_RENDERER=off` turns it off;
/// `ANYFETCH_RENDERER=<path>` selects a program; otherwise `lightpanda` is looked up on PATH.
pub fn renderer() -> Option<PathBuf> {
    find("ANYFETCH_RENDERER", "lightpanda")
}

/// Blood Browser, or `None` when it is off. `ANYFETCH_BLOOD=off` turns it off;
/// `ANYFETCH_BLOOD=<path>` selects a program; otherwise `blood-browser` is looked up on PATH.
pub fn blood() -> Option<PathBuf> {
    find("ANYFETCH_BLOOD", "blood-browser")
}

fn find(variable: &str, name: &str) -> Option<PathBuf> {
    match std::env::var_os(variable) {
        Some(value) if value == "off" => None,
        Some(value) if !value.is_empty() => Some(value.into()),
        _ => {
            let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut candidates = std::env::split_paths(&path).map(|folder| folder.join(&name));
            candidates.find(|candidate| candidate.is_file())
        }
    }
}

/// A page as an engine read it.
pub(crate) struct Page {
    pub url: String,
    pub html: String,
}

/// The page as Lightpanda shows it after its scripts ran.
pub(crate) async fn lightpanda(program: &Path, url: &str, direct: bool) -> Option<Page> {
    let arguments = ["fetch", "--json", "--dump", "html"];
    let wait = ["--wait-until", "networkidle", "--wait-ms", "10000"];
    let arguments = [&arguments[..], &wait].concat();
    run(program, &arguments, "--http-proxy", url, direct).await
}

/// The page from Blood Browser: as the site sent it, or with `scripts` after its scripts ran.
pub(crate) async fn blood_page(
    program: &Path,
    url: &str,
    scripts: bool,
    direct: bool,
) -> Option<Page> {
    let mut arguments = vec!["html", "--json", "--timeout-ms", "25000"];
    if scripts {
        arguments.extend(["--block", "image", "--block", "font", "--block", "media"]);
    } else {
        arguments.push("--no-js");
    }
    run(program, &arguments, "--proxy", url, direct).await
}

async fn run(
    program: &Path,
    arguments: &[&str],
    proxy_option: &str,
    url: &str,
    direct: bool,
) -> Option<Page> {
    let mut command = Command::new(program);
    command.args(arguments);
    // The program gets a local address without a login, so it never holds the proxy's password.
    let relay = if direct {
        None
    } else {
        Some(transport::Relay::start().await?)
    };
    if let Some(relay) = &relay {
        command.args([proxy_option, &relay.address]);
    }
    // The environment of an agent can hold keys, and these programs run code from the web.
    #[cfg(unix)]
    command.env_clear().envs(
        ["PATH", "LANG", "TZ", "SSL_CERT_FILE", "SSL_CERT_DIR"]
            .iter()
            .filter_map(|name| Some((name, std::env::var_os(name)?))),
    );
    command
        .arg(url)
        .env("LIGHTPANDA_DISABLE_TELEMETRY", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = start(program, command)?.wait_with_output();
    let output = tokio::time::timeout(transport::TIMEOUT, output).await;
    page(&output.ok()?.ok()?.stdout, url)
}

/// The page in the output of a program: JSON from both engines, or only the HTML from another
/// program. `None` when the site refused it or answered with a bot check.
fn page(output: &[u8], url: &str) -> Option<Page> {
    let (url, html) = match serde_json::from_slice::<Value>(output) {
        Ok(answer) => {
            let status = answer.get("status").or(answer.get("http_status"));
            if !(200..300).contains(&status?.as_u64()?) {
                return None;
            }
            let url = answer["url"].as_str().unwrap_or(url).to_owned();
            (url, answer["content"].as_str()?.to_owned())
        }
        Err(_) => (url.to_owned(), String::from_utf8_lossy(output).into_owned()),
    };
    (!html.trim().is_empty() && !challenge::waiting_page(&html)).then_some(Page { url, html })
}

/// Starts `command`. On Linux it can read the system folders and `program`, and no other file.
#[cfg(target_os = "linux")]
fn start(program: &Path, mut command: Command) -> Option<Child> {
    // The lock holds for the thread that takes it and for what that thread starts.
    let runtime = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        let locked = scope.spawn(|| {
            lock(program).ok()?;
            let _runtime = runtime.enter();
            command.spawn().ok()
        });
        locked.join().ok()?
    })
}

#[cfg(not(target_os = "linux"))]
fn start(_: &Path, mut command: Command) -> Option<Child> {
    command.spawn().ok()
}

/// Locks this thread with Landlock. A kernel without Landlock changes nothing.
#[cfg(target_os = "linux")]
fn lock(program: &Path) -> Result<(), landlock::RulesetError> {
    use landlock::{
        ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, path_beneath_rules,
    };
    const SYSTEM: [&str; 11] = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/opt",
        "/nix",
        "/etc",
        "/proc",
        "/sys",
        // Where /etc/resolv.conf points to with systemd.
        "/run/systemd/resolve",
    ];
    let abi = ABI::V3;
    let read = AccessFs::from_read(abi);
    Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .create()?
        .add_rules(path_beneath_rules(SYSTEM, read))?
        .add_rules(path_beneath_rules([program], read))?
        .add_rules(path_beneath_rules(["/dev"], AccessFs::from_all(abi)))?
        .restrict_self()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_a_page_that_the_site_served() {
        let read =
            |output: &str| page(output.as_bytes(), "https://a.example/").map(|page| page.url);
        let blood = r#"{"url":"https://b.example/","status":200,"content":"<p>Text</p>"}"#;
        assert_eq!(read(blood).as_deref(), Some("https://b.example/"));
        let lightpanda =
            r#"{"url":"https://b.example/","http_status":200,"content":"<p>Text</p>"}"#;
        assert_eq!(read(lightpanda).as_deref(), Some("https://b.example/"));
        assert!(read(&blood.replace("200", "403")).is_none());
        assert!(read(&lightpanda.replace("200", "0")).is_none());
        assert!(read(&blood.replace("<p>Text", "<title>Client Challenge</title><p>")).is_none());
        // Another program can print only the HTML.
        assert_eq!(read("<p>Text</p>").as_deref(), Some("https://a.example/"));
        assert!(read(" ").is_none());
    }
}
