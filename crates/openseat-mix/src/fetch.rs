//! The fetch phase: downloads through the build's proxy, up to eight at a
//! time.

use crate::budget::{self, BUILD, Budget, PACKAGE};
use crate::names::{self, https_host};
use crate::{Code, Failure, FetchPlan, GitPackage, HexPackage, git, unpack};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// How many packages are fetched at a time.
const AT_A_TIME: usize = 8;
/// How often a download is begun in all.
const TRIES: u32 = 3;
const MAX_REDIRECTS: usize = 5;
/// How long the other packages may take to stop after one has failed.
const GRACE: Duration = Duration::from_secs(5);

/// Fetches what the plan names into `deps/` of the project, which must not
/// be there yet or be empty. After a failure it is empty.
pub fn fetch(plan: &Path, project: &Path) -> Result<(), Failure> {
    let text =
        std::fs::read(plan).map_err(|e| Failure::io("cannot read the plan of the fetch", &e))?;
    let plan: FetchPlan = serde_json::from_slice(&text).map_err(|e| {
        Failure::new(
            Code::PackageBuildFailed,
            format!("the plan of the fetch cannot be read: {e}. The Hub wrote it; both must be of the same release"),
        )
    })?;
    names::check(&plan)?;
    let proxy = proxy()?;
    let deps = project.join("deps");
    prepare(&deps)?;
    let result = fetch_all(plan, &deps, &proxy);
    if result.is_err() {
        // The build has failed; this only frees its disk early.
        let _ = std::fs::remove_dir_all(&deps);
    }
    result
}

/// The build's proxy, the only way out. The variables a build has all name
/// it, and those that would bypass it are not read.
fn proxy() -> Result<String, Failure> {
    ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
        .ok_or_else(|| {
            Failure::new(
                Code::RepositoryUnreachable,
                "the build has no proxy (`https_proxy`), and nothing is fetched without one",
            )
        })
}

fn prepare(deps: &Path) -> Result<(), Failure> {
    let failed = |e: io::Error| Failure::io("cannot make the directory `deps`", &e);
    match std::fs::create_dir(deps) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let is_dir = std::fs::symlink_metadata(deps).map_err(failed)?.is_dir();
            if is_dir && std::fs::read_dir(deps).map_err(failed)?.next().is_none() {
                return Ok(());
            }
            Err(failed(e))
        }
        result => result.map_err(failed),
    }
}

/// Takes the next package until none is left or one has failed. One line of
/// `results` for each.
fn work(shared: &Shared, results: &mpsc::Sender<Result<(), Failure>>) {
    let hex = shared.plan.hex.len();
    while !shared.budget.is_stopped() {
        let n = shared.next.fetch_add(1, Ordering::Relaxed);
        let result = if let Some(package) = shared.plan.hex.get(n) {
            shared.hex(package)
        } else if let Some(package) = n.checked_sub(hex).and_then(|n| shared.plan.git.get(n)) {
            shared.git(package)
        } else {
            return;
        };
        if results.send(result).is_err() {
            return;
        }
    }
}

fn fetch_all(plan: FetchPlan, deps: &Path, proxy: &str) -> Result<(), Failure> {
    let count = plan.hex.len() + plan.git.len();
    let shared = Arc::new(Shared {
        agent: agent(proxy)?,
        plan,
        deps: deps.to_owned(),
        proxy: proxy.to_owned(),
        budget: Budget::new(BUILD),
        next: AtomicUsize::new(0),
    });
    let (sender, results) = mpsc::channel();
    for _ in 0..AT_A_TIME.min(count) {
        let (shared, sender) = (shared.clone(), sender.clone());
        std::thread::spawn(move || work(&shared, &sender));
    }
    drop(sender);
    let mut done = 0;
    while let Ok(result) = results.recv() {
        let Err(why) = result else {
            done += 1;
            continue;
        };
        shared.budget.stop();
        // The others stop at their next step. One that waits for a server
        // is not waited for: it writes nothing more, and ends with this
        // program.
        let until = Instant::now() + GRACE;
        while let Ok(_other) = results.recv_timeout(until.saturating_duration_since(Instant::now()))
        {
        }
        return Err(why);
    }
    if done != count {
        return Err(Failure::new(
            Code::PackageBuildFailed,
            "a part of the fetch ended before its work was done",
        ));
    }
    say(&format!("{count} packages checked and unpacked"));
    Ok(())
}

/// A line of the build's log.
fn say(line: &str) {
    let _ = writeln!(io::stdout(), "{line}");
}

/// Waits before the next try: half a second, then two.
pub(crate) fn pause(tried: u32) {
    std::thread::sleep(Duration::from_millis(500 * u64::from(tried * tried)));
}

fn agent(proxy: &str) -> Result<ureq::Agent, Failure> {
    // `new` reads no variable, so nothing bypasses the proxy.
    let proxy = ureq::Proxy::new(proxy).map_err(|e| {
        Failure::new(
            Code::RepositoryUnreachable,
            format!("the address of the build's proxy cannot be read: {e}"),
        )
    })?;
    // The platform's certificates, or those of `SSL_CERT_FILE`.
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    Ok(ureq::Agent::config_builder()
        .tls_config(tls)
        .proxy(Some(proxy))
        .https_only(true)
        .user_agent(concat!("openseat-mix/", env!("CARGO_PKG_VERSION")))
        .accept_encoding("identity")
        .http_status_as_error(false)
        // Followed here, so that a message can name the host.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(Some(Duration::from_secs(60)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .into())
}

/// Why a download ended.
enum Stop {
    /// Another try may succeed.
    Broken(String),
    Final(Failure),
}

struct Shared {
    agent: ureq::Agent,
    plan: FetchPlan,
    deps: PathBuf,
    proxy: String,
    budget: Budget,
    /// The next package: first those of Hex, then those of Git.
    next: AtomicUsize,
}

impl Shared {
    fn hex(&self, package: &HexPackage) -> Result<(), Failure> {
        let label = format!("`{}` {}", package.name, package.version);
        let mut tried = 1;
        let archive = loop {
            match self.download(package, &label) {
                Ok(archive) => break archive,
                Err(Stop::Final(failure)) => return Err(failure),
                Err(Stop::Broken(why)) if tried == TRIES => {
                    return Err(Failure::new(
                        Code::RepositoryUnreachable,
                        format!("cannot download {label}, tried {TRIES} times: {why}"),
                    ));
                }
                Err(Stop::Broken(_)) if self.budget.is_stopped() => {
                    return Err(budget::stopped());
                }
                Err(Stop::Broken(_)) => pause(tried),
            }
            tried += 1;
        };
        // A download that waited for its server when another package failed
        // ends here; the directory may be gone.
        if self.budget.is_stopped() {
            return Err(budget::stopped());
        }
        unpack::unpack(
            BufReader::new(archive),
            &self.deps.join(&package.app),
            &label,
            &PACKAGE,
            &self.budget,
        )?;
        say(&format!("{label} checked"));
        Ok(())
    }

    fn git(&self, package: &GitPackage) -> Result<(), Failure> {
        git::fetch(
            package,
            &self.deps.join(&package.app),
            &self.proxy,
            &self.budget,
        )?;
        say(&format!("`{}` at the commit {}", package.app, package.rev));
        Ok(())
    }

    /// The archive, whole and with the checksum of the lockfile.
    fn download(&self, package: &HexPackage, label: &str) -> Result<File, Stop> {
        let refuse = |why: String| Stop::Final(Failure::new(Code::PackageBuildFailed, why));
        let answer = self.answer(package, label)?;
        let mut body = answer.into_body().into_reader();
        let mut file = scratch_file()
            .map_err(|e| Stop::Final(Failure::io("cannot make a temporary file", &e)))?;
        let mut sum = Sha256::new();
        let mut size = 0;
        let mut buffer = [0; 64 * 1024];
        loop {
            let n = match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => return Err(Stop::Broken(e.to_string())),
            };
            size += n as u64;
            if size > PACKAGE.packed {
                return Err(refuse(format!(
                    "the archive of {label} is larger than {} MiB",
                    PACKAGE.packed >> 20
                )));
            }
            self.budget.download(n as u64).map_err(Stop::Final)?;
            sum.update(&buffer[..n]);
            file.write_all(&buffer[..n])
                .map_err(|e| Stop::Final(Failure::io(&format!("cannot store {label}"), &e)))?;
        }
        let found: String = sum.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if found != package.sha256 {
            return Err(refuse(format!(
                "{label} does not have the checksum of `mix.lock`: it is {found}, and the lockfile says {}. The archive was not opened",
                package.sha256
            )));
        }
        file.rewind()
            .map_err(|e| Stop::Final(Failure::io(&format!("cannot read {label}"), &e)))?;
        Ok(file)
    }

    /// The answer `200` for the package's archive, after redirects.
    fn answer(
        &self,
        package: &HexPackage,
        label: &str,
    ) -> Result<ureq::http::Response<ureq::Body>, Stop> {
        let refuse = |why: String| Stop::Final(Failure::new(Code::PackageBuildFailed, why));
        let mut url = format!(
            "{}/tarballs/{}-{}.tar",
            self.plan.repository.trim_end_matches('/'),
            package.name,
            package.version
        );
        for _ in 0..=MAX_REDIRECTS {
            let Some(host) = https_host(&url) else {
                return Err(refuse(format!(
                    "{label} is redirected to an address that is not a plain `https://` one"
                )));
            };
            let answer = self
                .agent
                .get(&url)
                .call()
                .map_err(|e| refused_by(&host, label, &e))?;
            let status = answer.status().as_u16();
            match status {
                200 => return Ok(answer),
                301 | 302 | 303 | 307 | 308 => {
                    let to = answer
                        .headers()
                        .get("location")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    // An address, or a path of the same server.
                    url = if to.starts_with('/') && !to.starts_with("//") {
                        let end = url[8..].find('/').map_or(url.len(), |at| at + 8);
                        format!("{}{to}", &url[..end])
                    } else {
                        to.to_owned()
                    };
                }
                408 | 429 | 500..=599 => {
                    return Err(Stop::Broken(format!("`{host}` answered {status}")));
                }
                _ => {
                    return Err(refuse(format!(
                        "`{host}` answered {status} for {label}. Is it still in the repository?"
                    )));
                }
            }
        }
        Err(refuse(format!(
            "{label} is redirected more than {MAX_REDIRECTS} times"
        )))
    }
}

fn refused_by(host: &str, label: &str, error: &ureq::Error) -> Stop {
    match error {
        // The build's proxy answers 403 for a host that is not allowed.
        ureq::Error::ConnectProxyFailed(why) if why.contains("403") => Stop::Final(Failure::new(
            Code::RepositoryDenied,
            format!(
                "{label} is downloaded from `{host}`, which is not in `repositories.allowed_hosts`. The operator adds the host there"
            ),
        )),
        error => Stop::Broken(format!("`{host}`: {error}")),
    }
}

/// A file for one archive, in the build's own `TMPDIR`. Its name is removed
/// at once, so nothing is left behind, and what was checked is what is
/// unpacked.
fn scratch_file() -> io::Result<File> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "openseat-mix-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without one of these a server could hold a build for its whole time.
    #[test]
    fn a_download_has_its_time_limits() {
        let agent = agent("http://127.0.0.1:1").unwrap();
        let timeouts = agent.config().timeouts();
        let minute = Some(Duration::from_secs(60));
        assert_eq!(timeouts.connect, minute);
        assert_eq!(timeouts.recv_response, minute);
        assert_eq!(agent.config().timeout_per_read(), minute);
        assert_eq!(timeouts.global, Some(Duration::from_secs(600)));
    }
}
