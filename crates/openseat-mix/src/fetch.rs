//! The fetch phase: downloads through the build's proxy, up to eight at a
//! time.

use crate::budget::{BUILD, Budget, PACKAGE};
use crate::names::{self, https_host};
use crate::{Code, Failure, FetchPlan, GitPackage, HexPackage, git, unpack};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many packages are fetched at a time.
const AT_A_TIME: usize = 8;
/// How often a download is begun in all.
const TRIES: u32 = 3;
const MAX_REDIRECTS: usize = 5;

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
    let result = fetch_all(&plan, &deps, &proxy);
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

enum Package<'a> {
    Hex(&'a HexPackage),
    Git(&'a GitPackage),
}

fn fetch_all(plan: &FetchPlan, deps: &Path, proxy: &str) -> Result<(), Failure> {
    let packages: Vec<Package<'_>> = plan
        .hex
        .iter()
        .map(Package::Hex)
        .chain(plan.git.iter().map(Package::Git))
        .collect();
    let source = Source {
        agent: agent(proxy)?,
        repository: plan.repository.trim_end_matches('/'),
        budget: Budget::new(BUILD),
        stopped: AtomicBool::new(false),
    };
    let next = AtomicUsize::new(0);
    let failure = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..AT_A_TIME.min(packages.len()) {
            scope.spawn(|| {
                while !source.stopped.load(Ordering::SeqCst)
                    && let Some(package) = packages.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let result = match package {
                        Package::Hex(package) => source.hex(package, deps),
                        Package::Git(package) => source.git(package, deps, proxy),
                    };
                    if let Err(why) = result {
                        // The first one is told; the others stop. In this
                        // order, or one that stops would be the first.
                        if let Ok(mut failure) = failure.lock() {
                            failure.get_or_insert(why);
                        }
                        source.stopped.store(true, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    if let Some(why) = failure.into_inner().unwrap_or_default() {
        return Err(why);
    }
    say(&format!("{} packages checked and unpacked", packages.len()));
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

struct Source<'a> {
    agent: ureq::Agent,
    repository: &'a str,
    budget: Budget,
    stopped: AtomicBool,
}

impl Source<'_> {
    fn hex(&self, package: &HexPackage, deps: &Path) -> Result<(), Failure> {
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
                Err(Stop::Broken(_)) => pause(tried),
            }
            tried += 1;
        };
        unpack::unpack(
            BufReader::new(archive),
            &deps.join(&package.app),
            &label,
            &PACKAGE,
            &self.budget,
        )?;
        say(&format!("{label} checked"));
        Ok(())
    }

    fn git(&self, package: &GitPackage, deps: &Path, proxy: &str) -> Result<(), Failure> {
        let into = deps.join(&package.app);
        git::fetch(package, &into, proxy)?;
        self.count(&into)?;
        say(&format!("`{}` at the commit {}", package.app, package.rev));
        Ok(())
    }

    /// Counts what `git` wrote toward the limits of the build. No link is
    /// followed.
    fn count(&self, dir: &Path) -> Result<(), Failure> {
        let failed = |e: io::Error| Failure::io("cannot read `deps`", &e);
        let mut dirs = vec![dir.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let meta = entry.metadata().map_err(failed)?;
                self.budget.write(meta.len())?;
                if meta.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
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
            if self.stopped.load(Ordering::SeqCst) {
                return Err(refuse("another package failed".into()));
            }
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
            self.repository, package.name, package.version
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
