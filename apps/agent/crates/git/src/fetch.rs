//! `git.fetch`: one ref of a source fetched into one ref of one repository.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    full_ref, invalid, parse, path, resolve, BlobRef, Failure, NodeSystem, REMOTE_SECONDS,
};

const CODE: &str = "git.fetch_failed";
/// The fixed askpass program: it prints the environment entry named by the prompt Git passes it as its one argument.
const ASKPASS: &str = "/usr/bin/printenv";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchInput {
    repository: String,
    source: Source,
    /// The ref the source holds, such as `refs/heads/main`.
    #[serde(rename = "ref")]
    reference: String,
    /// The ref it is stored as in the repository. Left out, a bundle's objects are imported and no ref is written.
    #[serde(default, deserialize_with = "crate::given")]
    into: Option<String>,
    /// Makes a missing repository bare, in the source's object format, once the source is known to hold the ref.
    #[serde(default)]
    create: bool,
    /// With `create`: `bare` is the default, and `worktree` makes a non-bare repository (feature `git.fetch.init`).
    #[serde(default, deserialize_with = "crate::given")]
    layout: Option<Layout>,
    /// The instance and user Git runs as, instead of the Node; a bundle path is then read inside the instance.
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    #[serde(default, deserialize_with = "crate::given")]
    account: Option<crate::HostAccount>,
    /// The non-root account Git runs as on the Node.
    #[serde(default, deserialize_with = "crate::given")]
    user: Option<crate::HostUser>,
    /// Mirror every source head into the corresponding origin tracking ref and prune absent heads.
    #[serde(default)]
    tracking_heads: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum Source {
    /// An https remote, with an optional `store` credential line (`https://<user>:<password>@<host>`) as a blob.
    Url {
        url: String,
        #[serde(default)]
        credential: Option<BlobRef>,
        /// The credential is delivered in memory for this order, without using the cache.
        #[serde(default, deserialize_with = "crate::given")]
        private_credential: Option<BlobRef>,
    },
    /// A bundle file on this host: the bundle transfer between two repositories.
    Bundle { path: String },
}

/// How `create` lays out a missing repository. Left out, it is bare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Layout {
    Bare,
    Worktree,
}

/// A credential for one host: what askpass answers when, and only when, the server asks.
pub(crate) struct Credential {
    /// The environment entries askpass reads: `GIT_ASKPASS` and one answer per prompt Git asks for the host.
    pub(crate) env: Vec<(String, String)>,
    /// Every form of the secret, decoded and as the line encodes it, to mask in any detail.
    masks: Vec<String>,
}

impl Drop for Credential {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.env.iter_mut().for_each(|(key, value)| {
            key.zeroize();
            value.zeroize();
        });
        self.masks.zeroize();
    }
}

/// A source whose operands are checked and whose credential is read.
enum Checked<'a> {
    Url(&'a str, Option<Credential>),
    Bundle(String),
}

/// What a fetch does with a missing repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    Create,
    Refuse,
}

/// What a fetch answers: the commit the ref now names, `null` when the source lacks the ref, and the changes made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fetched {
    /// The object `into` names after the fetch (without `into`, the bundle's object for the ref), or `None` when the source
    /// has no such ref.
    pub commit: Option<String>,
    /// 0 when `into` already named the source's object (without `into`, when the repository already held its commit),
    /// else 1 (2 when the repository was made too).
    pub changes: u32,
}

/// Fetches the source's ref into `into`, forced, so `into` mirrors the source. Without `into`, a bundle's objects are
/// imported into an existing repository and no ref or `FETCH_HEAD` is written. The source's ref and object format are read
/// first: a source without the ref changes nothing and makes no repository, and a repository is made in the source's format.
/// Before the repository exists, the read and the init run in a private empty folder, never inside another repository.
///
/// # Errors
///
/// `git.input_invalid`, `git.credential_missing`, `git.repository_missing`, `git.repository_refused`, `git.ref_symbolic`
/// or `git.fetch_failed`. No detail holds the credential, and a credentialed call keeps none of Git's own messages.
pub fn fetch(system: &NodeSystem, input: &Value) -> Result<Fetched, Failure> {
    fetch_with_private(system, input, |_| None)
}

/// Runs a fetch with a reader for an order's private in-memory credential.
///
/// # Errors
///
/// The errors of [`fetch`], including `git.credential_missing` when private content is unavailable.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn fetch_with_private(
    system: &NodeSystem,
    input: &Value,
    private: impl Fn(&str) -> Option<zeroize::Zeroizing<Vec<u8>>>,
) -> Result<Fetched, Failure> {
    let input: FetchInput = parse(input)?;
    let repository = path(&input.repository, "repository")?;
    crate::trustable(input.at.as_ref(), &repository)?;
    let reference = full_ref(&input.reference)?;
    let into = input.into.as_deref().map(full_ref).transpose()?;
    if into.is_none() && (input.create || !matches!(input.source, Source::Bundle { .. })) {
        return Err(invalid(
            "a fetch without into takes a bundle source and no create",
        ));
    }
    if input.layout.is_some() && !input.create {
        return Err(invalid("layout goes only with create"));
    }
    if input.at.is_some() && input.create {
        return Err(invalid("create makes a repository on the Node only"));
    }
    let user;
    let system = if let Some(host_user) = &input.user {
        user = host_user.apply(system, input.at.as_ref())?;
        &user
    } else {
        system
    };
    if let Some(at) = &input.at {
        at.checked()?;
    }
    // Every operand and the credential are checked before anything runs.
    let source = match &input.source {
        Source::Url {
            url,
            credential,
            private_credential,
        } => {
            let url = https(url)?;
            if credential.is_some() && private_credential.is_some() {
                return Err(invalid("a fetch takes only one credential"));
            }
            if input.at.is_some() && (credential.is_some() || private_credential.is_some()) {
                return Err(invalid("a credential never goes into an instance"));
            }
            let credential = if let Some(reference) = private_credential {
                use sha2::Digest as _;
                let digest = &reference.blob.sha256;
                let bytes = private(digest)
                    .filter(|bytes| {
                        format!("{:x}", sha2::Sha256::digest(bytes.as_slice())) == *digest
                    })
                    .ok_or_else(|| {
                        Failure::new(
                            "git.credential_missing",
                            "private credential is unavailable",
                        )
                    })?;
                Some(askpass(&bytes, url)?)
            } else {
                credential
                    .as_ref()
                    .map(|credential| {
                        askpass(&credential.bytes(system, "git.credential_missing")?, url)
                    })
                    .transpose()?
            };
            Checked::Url(url, credential)
        }
        Source::Bundle { path: bundle } => {
            let bundle = path(bundle, "bundle")?;
            Checked::Bundle(bundle.display().to_string())
        }
    };
    let masks: Vec<&str> = match &source {
        Checked::Url(_, Some(credential)) => credential.masks.iter().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    let system = &system.checkout_account(input.account.as_ref(), input.at.as_ref())?.targeted(input.at.as_ref(), None)?;
    if input.tracking_heads {
        let branch = reference
            .strip_prefix("refs/heads/")
            .ok_or_else(|| invalid("tracking_heads ref"))?;
        let expected = format!("refs/remotes/origin/{branch}");
        if into != Some(expected.as_str())
            || !matches!(source, Checked::Url(..))
            || input.user.is_none()
            || input
                .layout
                .is_some_and(|layout| layout != Layout::Worktree)
        {
            return Err(invalid(
                "tracking_heads needs host user, HTTPS, and the matching origin ref",
            ));
        }
        return mirror_heads(system, &repository, &source, &expected, input.create)
            .map_err(|failure| failure.without(&masks));
    }
    if let (Checked::Bundle(bundle), false) = (&source, system.in_guest()) {
        let plain = std::fs::symlink_metadata(bundle)
            .map_err(|error| Failure::new(CODE, format!("bundle: {error}")))?
            .is_file();
        if !plain {
            return Err(invalid("bundle is not a plain file"));
        }
    }
    if let (Checked::Bundle(bundle), true) = (&source, system.in_guest()) {
        // Inside the instance too the bundle must be a plain file itself: a final link is never followed.
        match system.probe(CODE, Path::new(bundle))?.0 {
            crate::Entry::Missing => {
                return Err(Failure::new(CODE, "bundle: No such file or directory"))
            }
            crate::Entry::File => {}
            crate::Entry::Folder | crate::Entry::Other => {
                return Err(invalid("bundle is not a plain file"))
            }
        }
    }
    let missing = if input.create {
        Missing::Create
    } else {
        Missing::Refuse
    };
    let Some(into) = into else {
        return imported(system, &repository, &source, reference);
    };
    converge(
        system,
        &repository,
        &source,
        reference,
        into,
        missing,
        input.layout.unwrap_or(Layout::Bare),
    )
    .map_err(|failure| failure.without(&masks))
}

/// A bundle's objects for `reference` imported into an existing repository, writing no ref, no `FETCH_HEAD`, and
/// starting no automatic gc or maintenance. The fetch checks the bundle's prerequisites before it writes any object, so a
/// repository that lacks one fails `git.fetch_failed` with no change.
fn imported(
    system: &NodeSystem,
    repository: &Path,
    source: &Checked<'_>,
    reference: &str,
) -> Result<Fetched, Failure> {
    let Checked::Bundle(bundle) = source else {
        return Err(invalid("a fetch without into takes a bundle source"));
    };
    if !system.exists(CODE, repository)? {
        return Err(Failure::new(
            "git.repository_missing",
            repository.display().to_string(),
        ));
    }
    crate::require_repository(system, CODE, repository, crate::Kind::Repository)?;
    let (mut settings, _) = transport(source);
    // The prerequisites are verified before every answer, so a repository that lacks one never reads as importable.
    let verified = system.run(
        REMOTE_SECONDS,
        repository,
        &settings,
        &[],
        &["bundle", "verify", "--quiet", "--", bundle.as_str()],
    )?;
    if verified.code != Some(0) {
        return Err(transport_failure(source, "bundle verify", &verified));
    }
    let Some(object) = listed(system, repository, source, reference)? else {
        return Ok(Fetched {
            commit: None,
            changes: 0,
        });
    };
    let held = system.text(CODE, repository, &["rev-parse", "--show-object-format"])?;
    if held.trim() != format(&object) {
        return Err(Failure::new(
            CODE,
            format!(
                "the repository is {}, the source {}",
                held.trim(),
                format(&object)
            ),
        ));
    }
    // The ref's object must peel to a commit (a commit, or a tag of one): a tree or blob is refused, before the fetch when
    // the repository already holds it and after the fetch otherwise, so the answer never names an object it did not verify.
    let had = peeled(system, repository, &object, "object")?.is_some();
    if had && peeled(system, repository, &object, "commit")?.is_none() {
        return Err(Failure::new(CODE, "the bundle's ref names no commit"));
    }
    settings.extend(["gc.auto=0".to_owned(), "maintenance.auto=false".to_owned()]);
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--",
        bundle.as_str(),
        reference,
    ];
    let ran = system.run(REMOTE_SECONDS, repository, &settings, &[], &args)?;
    if ran.code != Some(0) {
        return Err(transport_failure(source, "fetch", &ran));
    }
    if peeled(system, repository, &object, "commit")?.is_none() {
        return Err(Failure::new(CODE, "the bundle's ref names no commit"));
    }
    Ok(Fetched {
        commit: Some(object),
        changes: u32::from(!had),
    })
}

/// The object `<object>^{<kind>}` names (`kind` is `object` or `commit`), or `None` when the repository lacks it:
/// `rev-parse --verify --quiet` exits 0 with the id, and 1, silent, when nothing is there. Any other answer, such as an
/// object that peels to no commit, fails.
fn peeled(
    system: &NodeSystem,
    repository: &Path,
    object: &str,
    kind: &str,
) -> Result<Option<String>, Failure> {
    let peeled = format!("{object}^{{{kind}}}");
    let ran = system.git(
        crate::LOCAL_SECONDS,
        repository,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &peeled,
        ],
    )?;
    match ran.code {
        Some(0) => Ok(Some(String::from_utf8_lossy(&ran.stdout).trim().to_owned())),
        Some(1) if ran.stderr.trim().is_empty() => Ok(None),
        _ => Err(Failure::new(
            CODE,
            format!("rev-parse: {}", ran.stderr.trim()),
        )),
    }
}

fn converge(
    system: &NodeSystem,
    repository: &Path,
    source: &Checked<'_>,
    reference: &str,
    into: &str,
    missing: Missing,
    layout: Layout,
) -> Result<Fetched, Failure> {
    // As `Path::exists`: a link is followed, so a dangling one, a loop or a path below a file is a missing repository.
    let exists = system.exists(CODE, repository)?;
    if !exists && missing == Missing::Refuse {
        return Err(Failure::new(
            "git.repository_missing",
            repository.display().to_string(),
        ));
    }
    if exists {
        crate::require_repository(system, CODE, repository, crate::Kind::Repository)?;
        let before = resolve(system, CODE, repository, into)?;
        let Some(object) = listed(system, repository, source, reference)? else {
            return Ok(Fetched {
                commit: None,
                changes: 0,
            });
        };
        let held = system.text(CODE, repository, &["rev-parse", "--show-object-format"])?;
        if held.trim() != format(&object) {
            return Err(Failure::new(
                CODE,
                format!(
                    "the repository is {}, the source {}",
                    held.trim(),
                    format(&object)
                ),
            ));
        }
        let after = fetched(system, repository, source, reference, into)?;
        return Ok(Fetched {
            changes: u32::from(before.as_deref() != Some(after.as_str())),
            commit: Some(after),
        });
    }
    let scratch = Scratch::new(system.identity)?;
    let Some(object) = listed(system, &scratch.0, source, reference)? else {
        return Ok(Fetched {
            commit: None,
            changes: 0,
        });
    };
    let name = repository.display().to_string();
    let format_arg = format!("--object-format={}", format(&object));
    let args: Vec<&str> = if layout == Layout::Worktree {
        vec!["init", "--quiet", "--template=", &format_arg, "--", &name]
    } else {
        vec!["init", "--quiet", "--bare", &format_arg, "--", &name]
    };
    system.text(CODE, &scratch.0, &args)?;
    match fetched(system, repository, source, reference, into) {
        Ok(after) => Ok(Fetched {
            commit: Some(after),
            changes: 2,
        }),
        Err(failure) => {
            // A repository this order made holds nothing worth keeping when its one fetch failed.
            let _ = std::fs::remove_dir_all(repository);
            Err(failure)
        }
    }
}

/// Mirrors a repository's tracking namespace atomically and reads the requested ref back.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
fn mirror_heads(
    system: &NodeSystem,
    repository: &Path,
    source: &Checked<'_>,
    selected: &str,
    create: bool,
) -> Result<Fetched, Failure> {
    let Checked::Url(url, _) = source else {
        return Err(invalid("tracking_heads requires HTTPS"));
    };
    let (settings, credential) = transport(source);
    // Both remote calls below (the first listing of a new repository and the fetch) go through the service's relay, as every
    // other HTTPS fetch does: a Node that reaches its remote only through that relay can fetch a new repository too.
    let proxied = proxy_env(system, source, credential);
    let env = proxied.as_slice();
    let list = || {
        system.bytes(
            CODE,
            repository,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname) %(symref)",
                "refs/remotes/origin/",
            ],
        )
    };
    let created = !system.exists(CODE, repository)?;
    let before = if created {
        if !create {
            return Err(Failure::new(
                "git.repository_missing",
                "repository is absent",
            ));
        }
        let scratch = Scratch::new(system.identity)?;
        let heads = system.run(
            REMOTE_SECONDS,
            &scratch.0,
            &settings,
            env,
            &["ls-remote", "--refs", "--heads", "--", url],
        )?;
        if heads.code != Some(0) {
            return Err(transport_failure(source, "ls-remote", &heads));
        }
        let object = std::str::from_utf8(&heads.stdout)
            .ok()
            .and_then(|heads| heads.lines().next())
            .and_then(|entry| entry.split_once('\t'))
            .and_then(|(object, _)| crate::commit(object).ok())
            .ok_or_else(|| Failure::new(CODE, "the source holds no branch object"))?;
        let format_arg = format!("--object-format={}", format(object));
        let name = repository
            .to_str()
            .ok_or_else(|| invalid("repository is not UTF-8"))?;
        system.text(
            CODE,
            &scratch.0,
            &["init", "--quiet", "--template=", &format_arg, "--", name],
        )?;
        Vec::new()
    } else {
        crate::require_repository(system, CODE, repository, crate::Kind::WorkTree)?;
        let before = list()?;
        if before
            .split(|byte| *byte == b'\n')
            .any(|line| !line.is_empty() && !line.ends_with(b" "))
        {
            return Err(Failure::new(
                "git.ref_symbolic",
                "the tracking namespace has a symbolic ref",
            ));
        }
        before
    };
    let result = system.run(
        REMOTE_SECONDS,
        repository,
        &settings,
        env,
        &[
            "fetch",
            "--atomic",
            "--quiet",
            "--no-tags",
            "--prune",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
            url,
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    let verify = || {
        let result = result?;
        if result.code != Some(0) {
            return Err(transport_failure(source, "fetch", &result));
        }
        let after = list()?;
        let commit = resolve(system, CODE, repository, selected)?;
        Ok(Fetched {
            commit,
            changes: u32::from(created) + u32::from(before != after),
        })
    };
    let result = verify();
    if result.is_err() && created {
        let _ = std::fs::remove_dir_all(repository);
    }
    result
}

fn format(object: &str) -> &'static str {
    if object.len() == 64 {
        "sha256"
    } else {
        "sha1"
    }
}

/// A private empty folder for the calls that run before the repository exists; removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(user: Option<(u32, u32)>) -> Result<Self, Failure> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |at| at.as_nanos());
        let folder = std::env::temp_dir().join(format!(
            "git-fetch-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .map_err(|error| Failure::new(CODE, format!("scratch: {error}")))?;
        let scratch = Self(folder);
        if let Some((uid, gid)) = user {
            std::os::unix::fs::chown(&scratch.0, Some(uid), Some(gid))
                .map_err(|error| Failure::new(CODE, format!("scratch owner: {error}")))?;
        }
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

use std::os::unix::fs::DirBuilderExt as _;

/// The settings and environment one source's calls take.
fn transport<'a>(source: &'a Checked<'_>) -> (Vec<String>, &'a [(String, String)]) {
    match source {
        Checked::Url(_, credential) => (
            fetching("protocol.https.allow=always"),
            credential
                .as_ref()
                .map_or(&[][..], |credential| &credential.env),
        ),
        // A bundle is read through Git's file transport, and the file was checked to be a plain file.
        Checked::Bundle(_) => (fetching("protocol.file.allow=always"), &[]),
    }
}

/// The settings of a source's calls: no bundle URI, then the source's one transport. Git 2.53 downloads a configured
/// `fetch.bundleURI` before it asks the remote, whatever `protocol.allow` and `transfer.bundleURI` say, so the empty value
/// is what turns it off; `transfer.bundleURI=false` keeps a server from advertising one.
pub(crate) fn fetching(transport: &str) -> Vec<String> {
    ["transfer.bundleURI=false", "fetch.bundleURI=", transport]
        .iter()
        .map(|setting| (*setting).to_owned())
        .collect()
}

/// A failure of one transport call: Git's own message only when no credential took part.
fn transport_failure(source: &Checked<'_>, what: &str, ran: &crate::Ran) -> Failure {
    match source {
        Checked::Url(_, Some(_)) => Failure::new(
            CODE,
            format!(
                "{what} failed with exit {:?}; a credentialed call keeps no message",
                ran.code
            ),
        ),
        _ => Failure::new(CODE, format!("{what}: {}", ran.stderr.trim())),
    }
}

/// The service's plain HTTP relay, confined to Node HTTPS fetches. Its URL can carry no credentials.
fn proxy_env(system: &NodeSystem, source: &Checked<'_>, env: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = env.to_vec();
    if !system.in_guest() && matches!(source, Checked::Url(_, _)) {
        if let Some(proxy) = std::env::var("HTTPS_PROXY").ok().filter(|proxy| plain_proxy(proxy)) {
            env.push(("https_proxy".into(), proxy));
        }
    }
    env
}

fn plain_proxy(value: &str) -> bool {
    let Some((host, port)) = value.strip_prefix("http://")
        .map(|authority| authority.strip_suffix('/').unwrap_or(authority))
        .and_then(|authority| authority.rsplit_once(':')) else { return false };
    !host.is_empty() && host.len() <= 253
        && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}

/// The object the source's ref names, or `None` when the source lacks it.
fn listed(
    system: &NodeSystem,
    at: &Path,
    source: &Checked<'_>,
    reference: &str,
) -> Result<Option<String>, Failure> {
    let (settings, env) = transport(source);
    let (args, separator): (Vec<&str>, char) = match source {
        Checked::Url(url, _) => (vec!["ls-remote", "--refs", "--", url, reference], '\t'),
        Checked::Bundle(bundle) => (vec!["bundle", "list-heads", "--", bundle], ' '),
    };
    let ran = system.run(REMOTE_SECONDS, at, &settings, &proxy_env(system, source, env), &args)?;
    if ran.code != Some(0) {
        return Err(transport_failure(source, args[0], &ran));
    }
    let text = String::from_utf8_lossy(&ran.stdout);
    let object = text.lines().find_map(|line| {
        line.split_once(separator)
            .filter(|(_, name)| *name == reference)
            .map(|(object, _)| object.to_owned())
    });
    object
        .map(|object| {
            crate::commit(&object)
                .map(str::to_owned)
                .map_err(|_| Failure::new(CODE, "the source answered no object id"))
        })
        .transpose()
}

/// Fetches `+<ref>:<into>` and answers what `into` names afterwards.
fn fetched(
    system: &NodeSystem,
    repository: &Path,
    source: &Checked<'_>,
    reference: &str,
    into: &str,
) -> Result<String, Failure> {
    let (settings, env) = transport(source);
    let from = match source {
        Checked::Url(url, _) => *url,
        Checked::Bundle(bundle) => bundle.as_str(),
    };
    let refspec = format!("+{reference}:{into}");
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--",
        from,
        &refspec,
    ];
    let ran = system.run(REMOTE_SECONDS, repository, &settings, &proxy_env(system, source, env), &args)?;
    if ran.code != Some(0) {
        return Err(transport_failure(source, "fetch", &ran));
    }
    resolve(system, CODE, repository, into)?
        .ok_or_else(|| Failure::new(CODE, "the ref is missing after the fetch"))
}

/// An https URL with a host and nothing that can carry a secret or another meaning: no user information, query, fragment,
/// percent sign, space or control byte.
pub(crate) fn https(url: &str) -> Result<&str, Failure> {
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    if host.is_empty()
        || url.contains(['@', '?', '#', '%'])
        || url
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(invalid("url is not a plain https URL"));
    }
    Ok(url)
}

/// The askpass answers a `store` credential line gives for the URL's host. Git asks `Username for 'https://<host>': ` and
/// `Password for 'https://<user>@<host>': ` only when the server asks for authentication, and the fixed askpass prints the
/// environment entry of that exact name; nothing is sent before. The line must name the URL's own host over https.
pub(crate) fn askpass(line: &[u8], url: &str) -> Result<Credential, Failure> {
    let refused = || invalid("the credential is not a store line for the URL's host");
    let line = std::str::from_utf8(line)
        .map_err(|_| refused())?
        .trim_end_matches(['\n', '\r']);
    let rest = line.strip_prefix("https://").ok_or_else(refused)?;
    let (userinfo, host) = rest.rsplit_once('@').ok_or_else(refused)?;
    let host = host.trim_end_matches('/');
    let wanted = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    if host != wanted {
        return Err(refused());
    }
    let (encoded_user, encoded_password) = userinfo.split_once(':').ok_or_else(refused)?;
    let (user, password) = (
        decode(encoded_user).ok_or_else(refused)?,
        decode(encoded_password).ok_or_else(refused)?,
    );
    if user.is_empty()
        || password.is_empty()
        || user.contains(['\0', '\n'])
        || password.contains(['\0', '\n'])
    {
        return Err(refused());
    }
    let env = vec![
        ("GIT_ASKPASS".to_owned(), ASKPASS.to_owned()),
        (format!("Username for 'https://{host}': "), user.clone()),
        (
            format!("Password for 'https://{user}@{host}': "),
            password.clone(),
        ),
    ];
    Ok(Credential {
        env,
        masks: vec![password, encoded_password.to_owned(), userinfo.to_owned()],
    })
}

/// Percent-decoding of a credential line's user or password.
fn decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn private_fetch_credential_does_not_read_the_cache() {
        let input = serde_json::json!({
            "repository": "/repo",
            "source": {"url": {
                "url": "https://example.com/repo.git",
                "private_credential": {"blob": {"sha256": "a".repeat(64)}},
            }},
            "ref": "refs/heads/main",
            "into": "refs/remotes/origin/main",
        });
        let system = NodeSystem::new("/blobs");
        assert_eq!(
            fetch(&system, &input).unwrap_err().code,
            "git.credential_missing"
        );
        let failure = fetch_with_private(&system, &input, |_| {
            Some(zeroize::Zeroizing::new(b"wrong credential digest".to_vec()))
        })
        .unwrap_err();
        assert_eq!(failure.code, "git.credential_missing");
        assert!(!failure.detail.contains("wrong credential digest"));
    }

    /// Git's own credential prompt, through the fixed askpass and the environment the fetch would set: the answers arrive
    /// only because Git asked, and no header or configuration carries them.
    #[test]
    fn executor_proxy_is_a_plain_relay_without_credentials_or_url_overrides() {
        assert!(plain_proxy("http://10.253.4.1:3128"));
        assert!(plain_proxy("http://relay.internal:3128/"));
        for url in [
            "https://relay.internal:3128", "http://secret@relay:3128", "http://user:secret@relay:3128",
            "http://relay:0", "http://relay:65536", "http://relay/path:3128", "http://relay:3128?query",
        ] {
            assert!(!plain_proxy(url));
        }
    }

    #[test]
    fn git_asks_the_fixed_askpass_and_reads_the_answers_only_when_it_prompts() {
        let credential = askpass(
            b"https://x-access-token:s%40cret@example.com:8443\n",
            "https://example.com:8443/r.git",
        )
        .expect("line");
        assert!(credential
            .env
            .iter()
            .all(|(key, _)| !key.to_ascii_lowercase().contains("header")
                && !key.starts_with("GIT_CONFIG")));
        let mut fill = std::process::Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(
                credential
                    .env
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .args(["-c", "credential.helper=", "credential", "fill"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        std::io::Write::write_all(
            fill.stdin.as_mut().expect("stdin"),
            b"protocol=https\nhost=example.com:8443\n\n",
        )
        .expect("ask");
        let out = String::from_utf8(fill.wait_with_output().expect("answer").stdout).expect("text");
        assert!(
            out.contains("username=x-access-token\n") && out.contains("password=s@cret\n"),
            "{out}"
        );
        assert_eq!(
            credential.masks,
            ["s@cret", "s%40cret", "x-access-token:s%40cret"]
        );
        assert!(
            askpass(b"https://u:p@other.example/", "https://example.com/r.git").is_err(),
            "another host refuses"
        );
        assert!(askpass(b"http://u:p@example.com", "https://example.com/r.git").is_err());
    }
}
