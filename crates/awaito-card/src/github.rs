//! GitHub reads and writes through the `gh` CLI: PR facts, CI checks, deploy URLs, and the one Awaito comment
//! per PR, edited in place (product Rules 1, 6, 7 and 13).
//!
//! Everything degrades quietly: no `gh`, no login, offline or no PR all return None / empty lists. Only
//! [`GhClient::post_or_update_pr_comment`] returns an error, because a failed post must never look like a
//! successful one. All process calls go through [`CommandRunner`], so tests never touch the network.

use crate::types::{CiCheck, DeployLink, PostResult, PrInfo, PrReview};
use crate::util::py_splitlines;
use regex::Regex;
use serde_json::{Map, Value};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Every Awaito card comment starts with this marker.
pub const CARD_MARKER: &str = "<!-- awaito:handoff-card ";
/// Seconds a single `gh` call may take.
pub const GH_TIMEOUT: Duration = Duration::from_secs(30);

/// Fields asked from `gh pr view --json`.
pub const PR_FIELDS: &str = "number,url,title,state,isDraft,headRefOid,headRefName,baseRefName,mergedAt,\
reviewRequests,reviews,statusCheckRollup,comments,author";

/// GitHub's GraphQL API (what `gh pr view` reads) drops the `[bot]` suffix from app logins, so the deploy
/// bots are also known by name. These logins belong to the vendors' own accounts.
pub const DEPLOY_BOT_LOGINS: &[&str] = &[
    "vercel", "netlify", "cloudflare-workers-and-pages", "cloudflare-pages", "railway-app", "render", "fly-io",
    "github-actions", "firebase-hosting", "azure-static-web-apps", "aws-amplify-us-east-1", "amplify",
];

static DEPLOY_HOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)https?://[A-Za-z0-9.\-]+\.(?:vercel\.app|netlify\.app|pages\.dev|onrender\.com|up\.railway\.app|railway\.app|fly\.dev|workers\.dev|surge\.sh|web\.app|firebaseapp\.com|herokuapp\.com|azurestaticapps\.net|amplifyapp\.com)(?:/[^\s)\]>"'|]*)?"#,
    )
    .expect("deploy host regex")
});
static DEPLOY_CHECK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)vercel|netlify|cloudflare|pages|render|railway|fly|deploy|preview|firebase|amplify").unwrap()
});
static LIVE_WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:production|prod|live)\b").unwrap());
static OWNER_REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://[^/]+/([^/]+/[^/]+)/pull/\d+").unwrap());
static LOGIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9_-]{0,38})(?:\[bot\])?$").unwrap());

const PROVIDERS: &[(&str, &str)] = &[
    ("vercel", "Vercel"), ("netlify", "Netlify"), ("pages.dev", "Cloudflare Pages"), ("cloudflare", "Cloudflare Pages"),
    ("onrender", "Render"), ("render", "Render"), ("railway", "Railway"), ("fly.dev", "Fly"), ("fly", "Fly"),
    ("workers.dev", "Cloudflare Workers"), ("web.app", "Firebase"), ("firebase", "Firebase"),
    ("herokuapp", "Heroku"), ("amplifyapp", "AWS Amplify"), ("azurestaticapps", "Azure Static Web Apps"),
];

// ---------------------------------------------------------------- process runner

/// Exit code and captured output of one command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn new(code: i32, stdout: impl Into<String>, stderr: impl Into<String>) -> Self {
        CmdOutput { code, stdout: stdout.into(), stderr: stderr.into() }
    }
}

/// Runs external commands. Never panics or errors: a missing binary is exit 127, a timeout 124, any other
/// spawn failure 126.
pub trait CommandRunner {
    fn run(&self, args: &[String], cwd: Option<&Path>, input: Option<&str>) -> CmdOutput;
    /// Full path of `program` on PATH.
    fn which(&self, program: &str) -> Option<PathBuf>;
}

/// The real runner: `std::process` with a timeout, plus extra environment for every command it runs (for
/// example `GH_TOKEN` to act as one signed-in GitHub account without switching the active one).
#[derive(Clone)]
pub struct SystemRunner {
    pub timeout: Duration,
    env: Vec<(String, String)>,
    /// When set, every command runs here, whatever folder the caller asks for.
    fixed_cwd: Option<PathBuf>,
}

impl SystemRunner {
    /// Add `key=value` to the environment of every command this runner starts.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Run every command in `dir`, ignoring the folder a caller passes. A runner that carries a token uses a
    /// neutral folder, so the git calls gh makes never read a repo's own `.git/config` with the token set.
    #[must_use]
    pub fn with_fixed_cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.fixed_cwd = Some(dir.into());
        self
    }

    /// The folder every command runs in, when fixed.
    pub fn fixed_cwd(&self) -> Option<&Path> {
        self.fixed_cwd.as_deref()
    }
}

/// Debug names the extra variables but never prints their values: they can hold a token.
impl std::fmt::Debug for SystemRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<&str> = self.env.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("SystemRunner")
            .field("timeout", &self.timeout)
            .field("env", &keys)
            .field("fixed_cwd", &self.fixed_cwd)
            .finish()
    }
}

impl Default for SystemRunner {
    fn default() -> Self {
        SystemRunner { timeout: GH_TIMEOUT, env: Vec::new(), fixed_cwd: None }
    }
}

impl CommandRunner for SystemRunner {
    fn run(&self, args: &[String], cwd: Option<&Path>, input: Option<&str>) -> CmdOutput {
        let Some(prog) = args.first() else {
            return CmdOutput::new(126, "", "no command");
        };
        let mut cmd = Command::new(prog);
        cmd.args(&args[1..])
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = self.fixed_cwd.as_deref().or(cwd) {
            cmd.current_dir(dir);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return CmdOutput::new(127, "", format!("{prog}: not found"));
            }
            Err(e) => return CmdOutput::new(126, "", e.to_string()),
        };
        let writer = match (child.stdin.take(), input) {
            (Some(mut stdin), Some(text)) => {
                let data = text.as_bytes().to_vec();
                Some(thread::spawn(move || {
                    let _ = stdin.write_all(&data);
                }))
            }
            _ => None,
        };
        let read = |pipe: Option<Box<dyn Read + Send>>| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let out_t = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
        let err_t = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if start.elapsed() >= self.timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break None,
            }
        };
        if let Some(w) = writer {
            let _ = w.join();
        }
        let stdout = out_t.join().unwrap_or_default();
        let stderr = err_t.join().unwrap_or_default();
        match status {
            Some(st) => CmdOutput::new(st.code().unwrap_or(-1), stdout, stderr),
            None => CmdOutput::new(124, stdout, format!("{prog}: timed out after {}s", self.timeout.as_secs())),
        }
    }

    fn which(&self, program: &str) -> Option<PathBuf> {
        crate::which::which(program)
    }
}

// ---------------------------------------------------------------- errors

/// A post or update that did not go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhError(pub String);

impl fmt::Display for GhError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GhError {}

// ---------------------------------------------------------------- JSON helpers

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(v)` for scalar JSON values, None for null/empty/containers.
fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
        _ => None,
    }
}

fn as_u64(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------- pure parsing

/// `owner/repo` from a PR URL.
pub fn owner_repo_from_url(url: &str) -> Option<String> {
    OWNER_REPO.captures(url).map(|c| c[1].to_string())
}

fn provider(text: &str) -> String {
    let t = text.to_lowercase();
    PROVIDERS.iter().find(|(k, _)| t.contains(k)).map(|(_, n)| n.to_string()).unwrap_or_else(|| "Deploy".into())
}

/// "live" only when the surrounding text says production/live; previews are the safe default.
fn kind_for(context: &str) -> &'static str {
    if LIVE_WORDS.is_match(context) && !context.to_lowercase().contains("preview") { "live" } else { "preview" }
}

fn add_deploy(out: &mut Vec<DeployLink>, url: &str, kind: &str, provider: String, source: String) {
    let url = url.trim_end_matches(['.', ',', ';', ':']);
    if out.iter().any(|d| d.url == url) {
        return;
    }
    out.push(DeployLink { kind: kind.to_string(), url: url.to_string(), source, provider });
}

/// CI checks from `statusCheckRollup` (CheckRun and StatusContext entries).
pub fn parse_checks(rollup: Option<&Value>) -> Vec<CiCheck> {
    let mut out = Vec::new();
    let Some(Value::Array(items)) = rollup else { return out };
    for c in items {
        let Value::Object(c) = c else { continue };
        let is_status = c.get("__typename").and_then(Value::as_str) == Some("StatusContext")
            || (c.contains_key("context") && !c.contains_key("name"));
        if is_status {
            let state = text(c.get("state")).unwrap_or_default().to_uppercase();
            let status = if matches!(state.as_str(), "SUCCESS" | "FAILURE" | "ERROR") { "completed" } else { "in_progress" };
            let conclusion = match state.as_str() {
                "SUCCESS" => Some("success"),
                "FAILURE" => Some("failure"),
                "ERROR" => Some("error"),
                _ => None,
            };
            out.push(CiCheck {
                name: text(c.get("context")).unwrap_or_else(|| "status".into()),
                status: status.into(),
                conclusion: conclusion.map(str::to_string),
                details_url: c.get("targetUrl").and_then(Value::as_str).map(str::to_string),
                workflow: None,
            });
        } else {
            let status = text(c.get("status")).map(|s| s.to_lowercase()).unwrap_or_else(|| "completed".into());
            out.push(CiCheck {
                name: text(c.get("name")).unwrap_or_else(|| "check".into()),
                status,
                conclusion: text(c.get("conclusion")).map(|s| s.to_lowercase()),
                details_url: c.get("detailsUrl").and_then(Value::as_str).map(str::to_string),
                workflow: text(c.get("workflowName")),
            });
        }
    }
    out
}

/// (login, is a bot) for a PR comment from `gh pr view` (`author`) or the REST API (`user`).
pub fn comment_author(cm: &Map<String, Value>) -> (String, bool) {
    let (mut login, mut bot) = (String::new(), false);
    for key in ["author", "user"] {
        if let Some(Value::Object(who)) = cm.get(key) {
            if login.is_empty() {
                login = text(who.get("login")).unwrap_or_default();
            }
            let typ = text(who.get("type")).unwrap_or_default().to_lowercase();
            if typ == "bot" || who.get("is_bot") == Some(&Value::Bool(true))
                || who.get("__typename").and_then(Value::as_str) == Some("Bot")
            {
                bot = true;
            }
        }
    }
    if login.ends_with("[bot]") || DEPLOY_BOT_LOGINS.contains(&login.to_lowercase().as_str()) {
        bot = true;
    }
    (login, bot)
}

/// Preview and live URLs from deploy-looking checks and from PR comments (Awaito's own card excluded).
///
/// Comment URLs count only from bot accounts or the PR author: anyone else who comments a `*.vercel.app`
/// link must not be able to make the card claim a deploy.
pub fn extract_deploys(checks: &[CiCheck], comments: Option<&Value>, pr_author: Option<&str>) -> Vec<DeployLink> {
    let mut out = Vec::new();
    for c in checks {
        let url = c.details_url.as_deref().unwrap_or("");
        if url.is_empty() || !DEPLOY_CHECK.is_match(&format!("{} {}", c.name, url)) {
            continue;
        }
        if let Some(m) = DEPLOY_HOST.find(url) {
            add_deploy(&mut out, m.as_str(), kind_for(&c.name), provider(&format!("{}{}", c.name, url)),
                       format!("check {}", c.name));
        }
    }
    let pr_author = pr_author.filter(|a| !a.is_empty());
    if let Some(Value::Array(list)) = comments {
        for cm in list {
            let Value::Object(cm) = cm else { continue };
            let Some(body) = cm.get("body").and_then(Value::as_str) else { continue };
            if body.contains(CARD_MARKER) {
                continue;
            }
            let (author, is_bot) = comment_author(cm);
            let is_pr_author =
                pr_author.is_some_and(|a| !author.is_empty() && author.to_lowercase() == a.to_lowercase());
            if !is_bot && !is_pr_author {
                continue;
            }
            let source = if author.is_empty() { "PR comment".to_string() } else { format!("PR comment by {author}") };
            for line in py_splitlines(body) {
                for m in DEPLOY_HOST.find_iter(line) {
                    add_deploy(&mut out, m.as_str(), kind_for(line), provider(&format!("{} {}", m.as_str(), author)),
                               source.clone());
                }
            }
        }
    }
    out
}

/// PrInfo from `gh pr view --json <PR_FIELDS>` output.
pub fn pr_from_json(data: &Value) -> PrInfo {
    let empty = Map::new();
    let d = data.as_object().unwrap_or(&empty);
    let mut reviewers = Vec::new();
    if let Some(Value::Array(rr)) = d.get("reviewRequests") {
        for r in rr.iter().filter_map(Value::as_object) {
            if let Some(name) = text(r.get("login")).or_else(|| text(r.get("slug"))).or_else(|| text(r.get("name"))) {
                reviewers.push(name);
            }
        }
    }
    let mut reviews = Vec::new();
    if let Some(Value::Array(rs)) = d.get("reviews") {
        for r in rs.iter().filter_map(Value::as_object) {
            reviews.push(PrReview {
                author: r.get("author").and_then(Value::as_object).and_then(|a| text(a.get("login"))),
                state: text(r.get("state")),
                submitted_at: text(r.get("submittedAt")),
            });
        }
    }
    let checks = parse_checks(d.get("statusCheckRollup"));
    let url = text(d.get("url")).unwrap_or_default();
    let author = d.get("author").and_then(Value::as_object).and_then(|a| text(a.get("login")));
    let deploys = extract_deploys(&checks, d.get("comments"), author.as_deref());
    PrInfo {
        number: as_u64(d.get("number")).unwrap_or(0),
        owner_repo: owner_repo_from_url(&url),
        url,
        title: text(d.get("title")).unwrap_or_default(),
        state: text(d.get("state")).unwrap_or_default().to_uppercase(),
        is_draft: truthy(d.get("isDraft")),
        head_sha: text(d.get("headRefOid")),
        head_ref: text(d.get("headRefName")),
        base_ref: text(d.get("baseRefName")),
        author,
        merged_at: text(d.get("mergedAt")),
        requested_reviewers: reviewers,
        reviews,
        checks,
        deploys,
    }
}

/// `gh api --paginate` prints one JSON array per page, back to back.
pub fn json_chunks(text: &str) -> Vec<Value> {
    serde_json::Deserializer::from_str(text).into_iter::<Value>().map_while(Result::ok).collect()
}

// ---------------------------------------------------------------- the client

/// `gh` wrapper. The authenticated login is cached for the client's life (failures are not cached).
pub struct GhClient<R: CommandRunner = SystemRunner> {
    runner: R,
    login_cache: Mutex<Option<String>>,
}

impl GhClient<SystemRunner> {
    /// Client that runs the real `gh`.
    pub fn system() -> Self {
        GhClient::new(SystemRunner::default())
    }
}

impl<R: CommandRunner> GhClient<R> {
    pub fn new(runner: R) -> Self {
        GhClient { runner, login_cache: Mutex::new(None) }
    }

    pub fn runner(&self) -> &R {
        &self.runner
    }

    fn gh(&self, args: &[&str], cwd: Option<&Path>, input: Option<&str>) -> CmdOutput {
        let mut argv = vec!["gh".to_string()];
        argv.extend(args.iter().map(|a| a.to_string()));
        self.runner.run(&argv, cwd, input)
    }

    fn gh_json(&self, args: &[&str], cwd: Option<&Path>) -> Option<Value> {
        let out = self.gh(args, cwd, None);
        if out.code != 0 || out.stdout.trim().is_empty() {
            return None;
        }
        serde_json::from_str(&out.stdout).ok()
    }

    /// True when `gh` is on PATH.
    pub fn gh_available(&self) -> bool {
        self.runner.which("gh").is_some()
    }

    /// The login `gh` is authenticated as (`gh api user --jq .login`). None when gh is missing, logged out
    /// or offline.
    pub fn current_login(&self, cwd: Option<&Path>) -> Option<String> {
        if let Some(l) = self.login_cache.lock().ok().and_then(|g| g.clone()) {
            return Some(l);
        }
        let out = self.gh(&["api", "user", "--jq", ".login"], cwd, None);
        let login = out.stdout.trim().to_string();
        if out.code != 0 || !LOGIN_RE.is_match(&login) {
            return None;
        }
        if let Ok(mut g) = self.login_cache.lock() {
            *g = Some(login.clone());
        }
        Some(login)
    }

    /// `owner/repo` of the repo at `cwd`.
    pub fn repo_name_with_owner(&self, cwd: &Path) -> Option<String> {
        let data = self.gh_json(&["repo", "view", "--json", "nameWithOwner"], Some(cwd))?;
        text(data.get("nameWithOwner"))
    }

    /// GitHub Deployments for `sha` with their latest successful environment URL.
    pub fn github_deployments(&self, cwd: &Path, owner_repo: &str, sha: &str, limit: usize) -> Vec<DeployLink> {
        let mut out = Vec::new();
        let path = format!("repos/{owner_repo}/deployments?sha={sha}&per_page={limit}");
        let Some(Value::Array(deps)) = self.gh_json(&["api", &path], Some(cwd)) else { return out };
        for d in deps.iter().take(limit).filter_map(Value::as_object) {
            let Some(id) = text(d.get("id")) else { continue };
            let env = text(d.get("environment")).unwrap_or_default();
            let spath = format!("repos/{owner_repo}/deployments/{id}/statuses?per_page=5");
            let Some(Value::Array(statuses)) = self.gh_json(&["api", &spath], Some(cwd)) else { continue };
            for s in statuses.iter().filter_map(Value::as_object) {
                let url = text(s.get("environment_url")).or_else(|| text(s.get("target_url")));
                if let (Some("success"), Some(url)) = (s.get("state").and_then(Value::as_str), url) {
                    let prod = truthy(d.get("production_environment")) || LIVE_WORDS.is_match(&env);
                    add_deploy(&mut out, &url, if prod { "live" } else { "preview" },
                               provider(&format!("{env} {url}")), format!("GitHub deployment {env}").trim().to_string());
                    break;
                }
            }
        }
        out
    }

    /// PR for the current branch (or `pr`, a number or URL), with GitHub Deployments for its head. None
    /// without gh, login, network or a PR.
    pub fn fetch_pr_info(&self, cwd: &Path, pr: Option<&str>) -> Option<PrInfo> {
        self.fetch_pr_info_with(cwd, pr, true)
    }

    /// [`Self::fetch_pr_info`] with GitHub Deployments optional.
    pub fn fetch_pr_info_with(&self, cwd: &Path, pr: Option<&str>, with_deployments: bool) -> Option<PrInfo> {
        self.fetch_pr_info_in(cwd, None, pr, with_deployments)
    }

    /// [`Self::fetch_pr_info_with`] for `repo` (`owner/repo`, passed as `-R`) when given. With a repo the
    /// PR must be named: gh cannot find the current branch's PR from outside the checkout.
    pub fn fetch_pr_info_in(&self, cwd: &Path, repo: Option<&str>, pr: Option<&str>, with_deployments: bool) -> Option<PrInfo> {
        if !self.gh_available() {
            return None;
        }
        let mut args = vec!["pr", "view"];
        if let Some(p) = pr.filter(|p| !p.is_empty()) {
            args.push(p);
        }
        if let Some(r) = repo.filter(|r| !r.is_empty()) {
            args.extend(["-R", r]);
        }
        args.extend(["--json", PR_FIELDS]);
        let data = self.gh_json(&args, Some(cwd))?;
        if !truthy(data.get("number")) {
            return None;
        }
        let mut info = pr_from_json(&data);
        if with_deployments
            && let (Some(repo), Some(sha)) = (info.owner_repo.clone(), info.head_sha.clone())
        {
            for d in self.github_deployments(cwd, &repo, &sha, 5) {
                add_deploy(&mut info.deploys, &d.url, &d.kind, d.provider, d.source);
            }
        }
        Some(info)
    }

    /// ID of the newest PR comment that holds an Awaito card and was written by `viewer_login` (default: the
    /// gh login), or None. Someone else's comment with the marker is never edited: that would fail with a 403,
    /// or let another commenter decide where the card goes. Without a known login nothing matches.
    pub fn find_existing_card_comment(
        &self,
        cwd: &Path,
        owner_repo: &str,
        pr_number: u64,
        viewer_login: Option<&str>,
    ) -> Option<u64> {
        let login = match viewer_login.filter(|l| !l.is_empty()) {
            Some(l) => l.to_string(),
            None => self.current_login(Some(cwd))?,
        };
        let path = format!("repos/{owner_repo}/issues/{pr_number}/comments?per_page=100");
        let out = self.gh(&["api", "--paginate", &path], Some(cwd), None);
        if out.code != 0 {
            return None;
        }
        let want = login.to_lowercase();
        let mut found = None;
        for chunk in json_chunks(&out.stdout) {
            let Value::Array(list) = chunk else { continue };
            for c in list.iter().filter_map(Value::as_object) {
                let body = text(c.get("body")).unwrap_or_default();
                if !body.contains(CARD_MARKER) || !truthy(c.get("id")) {
                    continue;
                }
                let who = c.get("user").and_then(Value::as_object).and_then(|u| text(u.get("login")));
                if who.is_some_and(|w| w.to_lowercase() == want) {
                    found = as_u64(c.get("id")).or(found); // keep the newest (API returns oldest first)
                }
            }
        }
        found
    }

    /// Edit the viewer's newest Awaito comment in place (PATCH), or create one (POST).
    pub fn post_or_update_pr_comment(
        &self,
        cwd: &Path,
        owner_repo: Option<&str>,
        pr_number: u64,
        body: &str,
    ) -> Result<PostResult, GhError> {
        let repo = match owner_repo.filter(|r| !r.is_empty()) {
            Some(r) => r.to_string(),
            None => self
                .repo_name_with_owner(cwd)
                .ok_or_else(|| GhError("could not tell which GitHub repo this is (gh repo view failed)".into()))?,
        };
        let payload = serde_json::json!({ "body": body }).to_string();
        let existing = self.find_existing_card_comment(cwd, &repo, pr_number, None);
        let (method, path, action) = match existing {
            Some(id) => ("PATCH", format!("repos/{repo}/issues/comments/{id}"), "updated"),
            None => ("POST", format!("repos/{repo}/issues/{pr_number}/comments"), "created"),
        };
        let out = self.gh(&["api", "-X", method, &path, "--input", "-"], Some(cwd), Some(&payload));
        if out.code != 0 {
            let detail = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
            return Err(GhError(format!("gh api failed ({}): {detail}", out.code)));
        }
        let data: Value = serde_json::from_str(&out.stdout).unwrap_or(Value::Null);
        Ok(PostResult {
            action: action.into(),
            id: as_u64(data.get("id")).or(existing).unwrap_or(0),
            url: text(data.get("html_url")).unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    type Handler = Box<dyn Fn(&[String], Option<&str>) -> CmdOutput>;

    struct Fake {
        handler: Handler,
        calls: RefCell<Vec<(Vec<String>, Option<String>)>>,
        has_gh: bool,
    }

    impl Fake {
        fn new(f: impl Fn(&[String], Option<&str>) -> CmdOutput + 'static) -> Self {
            Fake { handler: Box::new(f), calls: RefCell::new(Vec::new()), has_gh: true }
        }
        fn last(&self) -> (Vec<String>, Option<String>) {
            self.calls.borrow().last().cloned().unwrap()
        }
        fn count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    impl CommandRunner for Fake {
        fn run(&self, args: &[String], _cwd: Option<&Path>, input: Option<&str>) -> CmdOutput {
            self.calls.borrow_mut().push((args.to_vec(), input.map(str::to_string)));
            (self.handler)(args, input)
        }
        fn which(&self, p: &str) -> Option<PathBuf> {
            (self.has_gh && p == "gh").then(|| PathBuf::from("/usr/bin/gh"))
        }
    }

    fn card() -> String {
        format!("<!-- awaito:handoff-card v=1 sha={} posted_at=2026-12-04T15:00:00Z -->\n### Awaito handoff card\n", "a".repeat(40))
    }

    fn is_login(a: &[String]) -> bool {
        a.iter().any(|x| x == "user")
    }

    fn head(a: &[String]) -> Vec<&str> {
        a.iter().take(5).map(String::as_str).collect()
    }

    fn poster(comments: String, login: Option<&'static str>) -> GhClient<Fake> {
        GhClient::new(Fake::new(move |a, _| {
            if is_login(a) {
                return match login {
                    Some(l) => CmdOutput::new(0, format!("{l}\n"), ""),
                    None => CmdOutput::new(1, "", "offline"),
                };
            }
            if a.iter().any(|x| x == "--paginate") {
                return CmdOutput::new(0, comments.clone(), "");
            }
            CmdOutput::new(0, json!({"id": 77, "html_url": "u"}).to_string(), "")
        }))
    }

    #[test]
    fn creates_when_no_card() {
        let pages = json!([{"id": 1, "body": "lgtm"}]).to_string() + &json!([{"id": 2, "body": "nice"}]).to_string();
        let c = GhClient::new(Fake::new(move |a, _| {
            if is_login(a) {
                return CmdOutput::new(0, "dev\n", "");
            }
            if a.iter().any(|x| x == "--paginate") {
                return CmdOutput::new(0, pages.clone(), "");
            }
            CmdOutput::new(0, json!({"id": 99, "html_url": "https://github.com/acme/app/pull/7#issuecomment-99"}).to_string(), "")
        }));
        let res = c.post_or_update_pr_comment(Path::new("/repo"), Some("acme/app"), 7, &card()).unwrap();
        assert_eq!(res, PostResult {
            action: "created".into(), id: 99, url: "https://github.com/acme/app/pull/7#issuecomment-99".into()
        });
        let (args, body) = c.runner().last();
        assert_eq!(head(&args), ["gh", "api", "-X", "POST", "repos/acme/app/issues/7/comments"]);
        assert_eq!(&args[5..], ["--input", "-"]);
        assert_eq!(serde_json::from_str::<Value>(&body.unwrap()).unwrap(), json!({"body": card()}));
    }

    #[test]
    fn updates_newest_own_card_in_place() {
        let me = json!({"login": "dev"});
        let pages = json!([{"id": 10, "body": card(), "user": me}, {"id": 11, "body": "hi"}]).to_string()
            + "\n" + &json!([{"id": 12, "body": card(), "user": me}]).to_string();
        let c = poster(pages, Some("dev"));
        let res = c.post_or_update_pr_comment(Path::new("/repo"), Some("acme/app"), 7, &card()).unwrap();
        assert_eq!(res.action, "updated");
        assert_eq!(head(&c.runner().last().0), ["gh", "api", "-X", "PATCH", "repos/acme/app/issues/comments/12"]);
    }

    #[test]
    fn strangers_marker_comment_is_ignored() {
        let c = poster(json!([{"id": 5, "body": card(), "user": {"login": "mallory"}}]).to_string(), Some("dev"));
        let res = c.post_or_update_pr_comment(Path::new("/repo"), Some("acme/app"), 7, &card()).unwrap();
        assert_eq!(res.action, "created");
        assert_eq!(head(&c.runner().last().0), ["gh", "api", "-X", "POST", "repos/acme/app/issues/7/comments"]);
    }

    #[test]
    fn own_card_is_updated_case_insensitive() {
        let c = poster(json!([{"id": 5, "body": card(), "user": {"login": "mallory"}},
                              {"id": 6, "body": card(), "user": {"login": "Dev"}}]).to_string(), Some("dev"));
        let res = c.post_or_update_pr_comment(Path::new("/repo"), Some("acme/app"), 7, &card()).unwrap();
        assert_eq!(res.action, "updated");
        assert_eq!(res.id, 77);
        assert_eq!(head(&c.runner().last().0), ["gh", "api", "-X", "PATCH", "repos/acme/app/issues/comments/6"]);
    }

    #[test]
    fn unknown_login_creates_new() {
        let c = poster(json!([{"id": 6, "body": card(), "user": {"login": "dev"}}]).to_string(), None);
        let res = c.post_or_update_pr_comment(Path::new("/repo"), Some("acme/app"), 7, &card()).unwrap();
        assert_eq!(res.action, "created");
    }

    #[test]
    fn explicit_viewer_login_filters() {
        let c = poster(json!([{"id": 6, "body": card(), "user": {"login": "dev"}}]).to_string(), None);
        assert_eq!(c.find_existing_card_comment(Path::new("/r"), "acme/app", 7, Some("DEV")), Some(6));
        assert_eq!(c.find_existing_card_comment(Path::new("/r"), "acme/app", 7, Some("other")), None);
    }

    #[test]
    fn failure_is_an_error() {
        let c = GhClient::new(Fake::new(|_, _| CmdOutput::new(1, "", "HTTP 403")));
        let err = c.post_or_update_pr_comment(Path::new("/repo"), Some("acme/app"), 7, &card()).unwrap_err();
        assert_eq!(err.to_string(), "gh api failed (1): HTTP 403");
    }

    #[test]
    fn missing_repo_is_an_error() {
        let c = GhClient::new(Fake::new(|_, _| CmdOutput::new(1, "", "not a repo")));
        assert!(c.post_or_update_pr_comment(Path::new("/repo"), None, 7, &card()).is_err());
        let c = GhClient::new(Fake::new(|a, _| {
            if a[1] == "repo" {
                return CmdOutput::new(0, r#"{"nameWithOwner":"acme/app"}"#, "");
            }
            CmdOutput::new(0, r#"{"id":5,"html_url":"h"}"#, "")
        }));
        let res = c.post_or_update_pr_comment(Path::new("/repo"), None, 7, "b").unwrap();
        assert_eq!(head(&c.runner().last().0)[4], "repos/acme/app/issues/7/comments");
        assert_eq!(res.id, 5);
    }

    #[test]
    fn current_login_cached_and_failure_not_cached() {
        let c = GhClient::new(Fake::new(|_, _| CmdOutput::new(1, "", "offline")));
        assert_eq!(c.current_login(None), None);
        assert_eq!(c.current_login(None), None);
        assert_eq!(c.runner().count(), 2);
        let c = GhClient::new(Fake::new(|_, _| CmdOutput::new(0, "dev\n", "")));
        assert_eq!(c.current_login(None).as_deref(), Some("dev"));
        assert_eq!(c.current_login(None).as_deref(), Some("dev"));
        assert_eq!(c.runner().count(), 1);
        assert_eq!(c.runner().last().0, ["gh", "api", "user", "--jq", ".login"]);
        let c = GhClient::new(Fake::new(|_, _| CmdOutput::new(0, "not a login!\n", "")));
        assert_eq!(c.current_login(None), None);
    }

    #[test]
    fn deploys_only_from_bots_and_pr_author() {
        let comments = json!([
            {"body": "try https://evil-preview.vercel.app", "author": {"login": "mallory"}},
            {"body": "Preview: https://app-git-x.vercel.app", "author": {"login": "vercel"}},
            {"body": "Deploy preview https://deploy-preview-7--site.netlify.app", "user": {"login": "netlify[bot]", "type": "Bot"}},
            {"body": "my preview https://mine.pages.dev", "author": {"login": "Dev"}},
            {"body": "<!-- awaito:handoff-card v=1 --> https://card.vercel.app", "author": {"login": "dev"}},
        ]);
        let d = extract_deploys(&[], Some(&comments), Some("dev"));
        let urls: Vec<&str> = d.iter().map(|x| x.url.as_str()).collect();
        assert_eq!(urls, ["https://app-git-x.vercel.app", "https://deploy-preview-7--site.netlify.app", "https://mine.pages.dev"]);
        assert_eq!(d[0].provider, "Vercel");
        assert_eq!(d[0].source, "PR comment by vercel");
        assert_eq!(d[1].provider, "Netlify");
        assert_eq!(d[2].provider, "Cloudflare Pages");
    }

    #[test]
    fn no_pr_author_means_bots_only() {
        let comments = json!([{"body": "https://mine.pages.dev", "author": {"login": "dev"}}]);
        assert!(extract_deploys(&[], Some(&comments), None).is_empty());
    }

    #[test]
    fn live_kind_and_check_deploys() {
        let comments = json!([{"body": "Production: https://app.vercel.app.\nPreview (prod branch): https://p.vercel.app", "author": {"login": "vercel"}}]);
        let checks = vec![CiCheck {
            name: "Vercel Preview".into(), status: "completed".into(), conclusion: Some("success".into()),
            details_url: Some("https://app-git-y.vercel.app/x".into()), workflow: None,
        }, CiCheck { name: "unit".into(), details_url: Some("https://ci.example.com/run/1".into()), ..Default::default() }];
        let d = extract_deploys(&checks, Some(&comments), None);
        assert_eq!(d[0].url, "https://app-git-y.vercel.app/x");
        assert_eq!(d[0].source, "check Vercel Preview");
        assert_eq!(d[0].kind, "preview");
        assert_eq!((d[1].url.as_str(), d[1].kind.as_str()), ("https://app.vercel.app", "live"));
        assert_eq!(d[2].kind, "preview");
        assert_eq!(d.len(), 3);
    }

    #[test]
    fn parses_pr_json() {
        let data = json!({
            "number": 142, "url": "https://github.com/acme/app/pull/142", "title": "Rate limiting", "state": "open",
            "isDraft": true, "headRefOid": "abc", "headRefName": "feat/x", "baseRefName": "main", "mergedAt": null,
            "author": {"login": "dev"},
            "reviewRequests": [{"login": "rev"}, {"slug": "core-team"}, {"name": "Team"}, "junk"],
            "reviews": [{"author": {"login": "rev"}, "state": "APPROVED", "submittedAt": "2026-12-04T10:00:00Z"}],
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "FAILURE", "detailsUrl": "https://x", "workflowName": "CI"},
                {"__typename": "StatusContext", "context": "vercel", "state": "SUCCESS", "targetUrl": "https://app-git-x.vercel.app"},
                {"context": "ci/legacy", "state": "PENDING"},
                {"name": "lint", "status": "IN_PROGRESS"}
            ],
            "comments": [{"body": "https://mine.pages.dev", "author": {"login": "dev"}}]
        });
        let pr = pr_from_json(&data);
        assert_eq!(pr.number, 142);
        assert_eq!(pr.state, "OPEN");
        assert!(pr.is_draft);
        assert_eq!(pr.owner_repo.as_deref(), Some("acme/app"));
        assert_eq!(pr.author.as_deref(), Some("dev"));
        assert_eq!(pr.merged_at, None);
        assert_eq!(pr.requested_reviewers, ["rev", "core-team", "Team"]);
        assert_eq!(pr.reviews[0].state.as_deref(), Some("APPROVED"));
        assert_eq!(pr.checks.len(), 4);
        assert_eq!(pr.checks[0].outcome(), "fail");
        assert_eq!(pr.checks[0].workflow.as_deref(), Some("CI"));
        assert_eq!(pr.checks[1].outcome(), "pass");
        assert_eq!(pr.checks[2].outcome(), "pending");
        assert_eq!(pr.checks[3].status, "in_progress");
        let urls: Vec<&str> = pr.deploys.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, ["https://app-git-x.vercel.app", "https://mine.pages.dev"]);
    }

    #[test]
    fn fetch_pr_info_through_runner() {
        let pr = json!({"number": 7, "url": "https://github.com/acme/app/pull/7", "headRefOid": "abc123",
                        "title": "t", "state": "OPEN", "author": {"login": "dev"}}).to_string();
        let c = GhClient::new(Fake::new(move |a, _| {
            let joined = a.join(" ");
            if joined.starts_with("gh pr view") {
                assert!(joined.contains("--json number,url,title"));
                return CmdOutput::new(0, pr.clone(), "");
            }
            if joined.contains("/deployments?sha=abc123") {
                return CmdOutput::new(0, json!([{"id": 9, "environment": "Production", "production_environment": true}]).to_string(), "");
            }
            if joined.contains("/deployments/9/statuses") {
                return CmdOutput::new(0, json!([{"state": "success", "environment_url": "https://app.vercel.app"}]).to_string(), "");
            }
            CmdOutput::new(1, "", "?")
        }));
        let info = c.fetch_pr_info(Path::new("/r"), Some("7")).unwrap();
        assert_eq!(info.number, 7);
        assert_eq!(info.deploys.len(), 1);
        assert_eq!(info.deploys[0].kind, "live");
        assert_eq!(info.deploys[0].source, "GitHub deployment Production");
        assert_eq!(info.deploys[0].provider, "Vercel");

        let mut none = Fake::new(|_, _| CmdOutput::new(0, "{}", ""));
        none.has_gh = false;
        assert!(GhClient::new(none).fetch_pr_info(Path::new("/r"), None).is_none());
        let c = GhClient::new(Fake::new(|_, _| CmdOutput::new(1, "", "no pr")));
        assert!(c.fetch_pr_info(Path::new("/r"), None).is_none());
        assert!(c.gh_available());
    }

    #[test]
    fn json_chunks_handles_pages() {
        assert_eq!(json_chunks("[1]\n[2] [3]").len(), 3);
        assert_eq!(json_chunks("").len(), 0);
        assert_eq!(json_chunks("[1] garbage").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn system_runner_env_reaches_the_command_and_stays_out_of_debug() {
        let r = SystemRunner::default().with_env("AWAITO_TEST_SECRET", "s3cret-value");
        let out = r.run(&["sh".into(), "-c".into(), "printf %s \"$AWAITO_TEST_SECRET\"".into()], None, None);
        assert_eq!(out.stdout, "s3cret-value");
        let dbg = format!("{r:?}");
        assert!(dbg.contains("AWAITO_TEST_SECRET"), "{dbg}");
        assert!(!dbg.contains("s3cret"), "{dbg}");
    }

    #[test]
    fn system_runner_missing_binary_and_io() {
        let r = SystemRunner::default();
        let out = r.run(&["awaito-no-such-binary-xyz".into()], None, None);
        assert_eq!(out.code, 127);
        if cfg!(unix) {
            let out = r.run(&["sh".into(), "-c".into(), "cat; echo err >&2; exit 3".into()], None, Some("hi"));
            assert_eq!(out, CmdOutput::new(3, "hi", "err\n"));
            let slow = SystemRunner { timeout: Duration::from_millis(200), ..Default::default() };
            let out = slow.run(&["sh".into(), "-c".into(), "sleep 5".into()], None, None);
            assert_eq!(out.code, 124);
        }
    }
}
