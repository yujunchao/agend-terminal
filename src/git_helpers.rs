//! Git helper functions — single source of truth for remote/branch detection.

use std::path::Path;
use std::time::Duration;

/// Windows `CREATE_NO_WINDOW` (0x0800_0000). Without it EVERY console
/// subprocess the daemon spawns (git / gh) allocates a VISIBLE console window
/// that flashes on the operator's desktop and steals focus. The daemon's
/// steady-state sweeps (branch scan / pr_state / task_sweep / ci_watch) run
/// several git ops per branch per pass, so this was 1-2 window flashes PER
/// SECOND, continuously — reported by the operator 2026-09-06.
///
/// ⚠️ The flag ONLY suppresses the window. It does NOT detach the child and does
/// NOT change stdio: the captured stdout/stderr pipes this module relies on are
/// unaffected (a piped child needs no console of its own).
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows `CREATE_NEW_PROCESS_GROUP` (0x0000_0200) — group isolation, MANDATORY
/// for the timeout kill path: `kill_process_tree` resolves the group, so without
/// isolation it would resolve to the DAEMON's own group and kill the daemon.
#[cfg(windows)]
pub(crate) const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Creation flags EVERY daemon-spawned console child must carry on Windows:
/// group isolation (so the timeout kill is safe) PLUS no visible console window
/// (so the operator's desktop stays quiet). Single source of truth — new spawn
/// sites go through this instead of hand-writing hex.
#[cfg(windows)]
pub(crate) fn no_window_flags() -> u32 {
    CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
}

/// #1897: bound for LOCAL git ops (branch / worktree add / rev-parse / status /
/// remote get-url / log / diff / reset). These don't hit the network; a healthy
/// one is sub-second and the only legitimate slowness is a contended
/// `.git/index.lock` or a large worktree-add checkout. 60s is far above any real
/// local op, so it never false-kills a legit op but still fails fast instead of
/// hanging the daemon forever (the #1893/RC1 root cause).
pub(crate) const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(60);

// CR-2026-06-14 F3: the former `NETWORK_GIT_TIMEOUT` (300s) const was consumed
// only by `dispatch_hook::ensure_branch_exists`'s dispatch-time fetches. Those
// now use the tighter `DISPATCH_FETCH_TIMEOUT` (bounded under the 30s `send`
// proxy budget), leaving the 300s const with zero users — removed rather than
// left as dead code. A future network-git op that genuinely needs minutes
// should reintroduce a purpose-named bound at its own call site.

/// Applied to EVERY daemon-spawned console child (`git` / `gh` / any other
/// console binary) so it does not flash a window on the operator's desktop.
///
/// Why a trait rather than "remember to pass the flag": the daemon has a dozen
/// production spawn sites for `git`/`gh` OUTSIDE [`spawn_group_bounded`], and the
/// ones that matter most sit in per-tick sweeps that run several ops per branch
/// per pass. Forgetting the flag at ONE new site is invisible in review — nothing
/// fails, no test goes red — and immediately visible to the operator as a window
/// flashing once or twice a second. The invariant test in this module's `tests`
/// enforces it mechanically so the knowledge need not live in anyone's memory.
///
/// On non-Windows this is a NO-OP returning `self` unchanged: Unix has no
/// console-window concept, and an identical call site on every platform is what
/// lets the invariant test be a simple textual scan.
pub(crate) trait NoWindowExt {
    /// Suppress the console window this child would otherwise allocate.
    fn no_window(&mut self) -> &mut Self;
}

impl NoWindowExt for std::process::Command {
    #[cfg(windows)]
    fn no_window(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(no_window_flags())
    }

    #[cfg(not(windows))]
    fn no_window(&mut self) -> &mut Self {
        self
    }
}

/// #781 Piece 6 — daemon-internal `git` subprocess wrapper that always
/// sets `AGEND_GIT_BYPASS=1`. Centralizes the bypass-env contract so
/// adding a new git call cannot silently trip the fleet-managed
/// `git worktree` / `git branch` shim deny.
///
/// Originated in #780 as a private `fn` inside `mcp::handlers::ci::mod`.
/// Promoted to `pub(crate)` in `git_helpers` for #781 so both
/// `handle_checkout_repo` and `dispatch_auto_bind_lease`'s
/// `ensure_branch_exists` extraction share a single bypass-env helper.
///
/// #1897: previously a bare `.output()` (UNBOUNDED) — a git blocked on a
/// contended `.git/index.lock` hung the daemon forever. Now routes through
/// [`git_bypass_timeout`] with the generous [`LOCAL_GIT_TIMEOUT`] so a stuck
/// local git fails fast with a clear `Err(TimedOut)` the caller can handle. The
/// fast path is byte-identical to before (same captured `Output`).
pub(crate) fn git_bypass(cwd: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    git_bypass_timeout(cwd, args, LOCAL_GIT_TIMEOUT)
}

/// W1.2 closeout: always-bypass + [`LOCAL_GIT_TIMEOUT`] git spawn with **no**
/// `current_dir`. Use when git must resolve the repo from absolute path args
/// alone (e.g. `git worktree remove --force /abs/path` with empty owning-repo
/// cwd). Same timeout + process-group kill as [`git_bypass`]; only the cwd
/// binding differs.
pub(crate) fn git_bypass_no_cwd(args: &[&str]) -> std::io::Result<std::process::Output> {
    git_bypass_no_cwd_timeout(args, LOCAL_GIT_TIMEOUT)
}

/// Like [`git_bypass_no_cwd`] with an explicit timeout bound.
pub(crate) fn git_bypass_no_cwd_timeout(
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    if let Some(sub) = args.first() {
        if matches!(
            *sub,
            "worktree" | "branch" | "checkout" | "switch" | "reset" | "clean" | "commit" | "push"
        ) {
            tracing::info!(
                target: "agend_git_bypass",
                op = %sub,
                args = ?args,
                cwd = "(none)",
                ctx = %crate::event_log::caller_process_context(),
                "#2158 AGEND_GIT_BYPASS mutating git op (no-cwd)"
            );
        }
    }
    // git-raw-allowed: no-cwd path is the single intentional raw Command in
    // git_helpers outside the cwd-bound git_bypass_timeout chokepoint — still
    // always AGEND_GIT_BYPASS + spawn_group_bounded timeout/kill.
    let mut cmd = std::process::Command::new("git");
    cmd.args(args).env("AGEND_GIT_BYPASS", "1");
    spawn_group_bounded(
        cmd,
        &format!("git {:?}", &args[..1.min(args.len())]),
        timeout,
    )
}

/// Like `git_bypass` but with a process-level timeout. Spawns the git
/// subprocess and polls `try_wait` until either the process exits or the
/// deadline is reached, at which point the git process group is killed.
///
/// #1897: two hardening changes (callers' observable contract is unchanged —
/// still `Ok(Output)` on completion, `Err(TimedOut)` on deadline):
///  - git runs in its OWN process group (`process_group(0)` /
///    `CREATE_NEW_PROCESS_GROUP`). This is MANDATORY for the kill below:
///    `kill_process_tree` resolves the pgid via `getpgid`, so without isolation
///    it would resolve to the DAEMON's group and kill the daemon.
///  - on timeout we kill the whole git PROCESS GROUP (git + its sub-helpers like
///    `git-remote-https` / pack) via `process::kill_process_tree`, not just the
///    immediate child — so a wedged fetch's network helper can't orphan.
pub(crate) fn git_bypass_timeout(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    // #2158 PR2 (iii): audit a MUTATING bypass git op with caller process context so
    // a transient process creating stray worktrees / branches via AGEND_GIT_BYPASS
    // is traceable in daemon.log (the operator forensics surface). Read-only ops
    // (status / rev-parse / log / …) are skipped to avoid flooding the log.
    //
    // Scope note: this audits the DAEMON's OWN bypass git. The #2158 incident's
    // stray worktrees were created SHIM-side (the `agend-git` binary honouring
    // AGEND_GIT_BYPASS for a sub-agent's own `git worktree add`) — a separate
    // process + surface, tracked as a follow-up. `event_log` (operator-visible) is
    // not used here: this choke has no `home`, and threading it through every caller
    // is disproportionate — `tracing` keeps the line greppable without that churn.
    if let Some(sub) = args.first() {
        if matches!(
            *sub,
            "worktree" | "branch" | "checkout" | "switch" | "reset" | "clean" | "commit" | "push"
        ) {
            tracing::info!(
                target: "agend_git_bypass",
                op = %sub,
                args = ?args,
                cwd = %cwd.display(),
                ctx = %crate::event_log::caller_process_context(),
                "#2158 AGEND_GIT_BYPASS mutating git op"
            );
        }
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(args).current_dir(cwd).env("AGEND_GIT_BYPASS", "1");
    spawn_group_bounded(cmd, &format!("git {:?}", &args[..1]), timeout)
}

/// #1897: spawn `cmd` in its OWN process group, capture stdout/stderr, and bound
/// it by `timeout`. On the deadline, kill the whole process group (the child +
/// its sub-helpers) via `process::kill_process_tree` and return `Err(TimedOut)`.
///
/// Extracted from [`git_bypass_timeout`] so the timeout + process-group-kill
/// mechanism is unit-testable with a `sleep` stub (the git path is identical —
/// same `Command` minus the binary). Process-group isolation is MANDATORY:
/// `kill_process_tree` resolves the pgid via `getpgid`, so without isolation the
/// kill would resolve to the DAEMON's group and kill the daemon.
///
/// #1899: `pub(crate)` so NON-bypass prod git sites (ones that deliberately do
/// NOT set `AGEND_GIT_BYPASS`) can pass their own pre-built `Command` to get the
/// same bound + safe process-group kill while preserving their env/bypass
/// behaviour — instead of being forced through [`git_bypass_timeout`] (which
/// always sets the bypass env).
///
/// CR-2026-06-14 #5 (deadlock-safety): stdout AND stderr are drained on dedicated
/// SCOPED reader threads CONCURRENTLY with the wait poll. The OS pipe buffer is
/// small and fixed (macOS ~16KB, non-growing); a child that emits more than one
/// buffer's worth (e.g. `gh api .../compare` returning a multi-MB diff JSON,
/// reached via `merge_freshness`/`task_sweep`) blocks in `write()` until a reader
/// drains the pipe. The earlier loop only `try_wait()`d — never reading until
/// after exit — so such a child never exited, hit the deadline, and was
/// false-timeout-killed. The scoped readers keep both pipes drained so the child
/// can always make progress to exit (this is what std's `wait_with_output` does
/// via `read2`, reconstructed here so it composes with the timeout poll). Scoped
/// threads are joined for free at scope close, so they cannot leak — §10.5's
/// graceful-join, compiler-enforced.
pub(crate) fn spawn_group_bounded(
    mut cmd: std::process::Command,
    label: &str,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Group isolation only; NOT detached — we keep the captured stdout/stderr.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP — group isolation, not DETACHED (the timeout
        // kill path depends on it). CREATE_NO_WINDOW — no visible console window;
        // without it every git/gh call flashes a window on the operator's desktop.
        cmd.creation_flags(no_window_flags());
    }
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    // Drain both pipes concurrently with the wait poll using SCOPED threads. A
    // scope is GUARANTEED to join every thread it spawned before it returns —
    // including on early `return` from the closure below — so these readers can
    // never outlive the call or leak (the §10.5 graceful-join contract, here
    // compiler-enforced; scoped `s.spawn` is categorically outside the
    // detached-spawn rule the audit guards). Every non-normal exit path kills the
    // child FIRST so its pipes close → the readers hit EOF → the scope's implicit
    // join completes instead of blocking forever.
    std::thread::scope(|s| {
        let stdout_reader = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = stdout_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_reader = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = stderr_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });

        // #1897: poll with EXPONENTIAL BACKOFF (1ms → 50ms cap). The previous
        // fixed 200ms poll added up to 200ms of latency per git call vs the old
        // immediate `.output()`, which PERTURBED timing-sensitive concurrent
        // callers (the `checkout_bind_true_concurrent_branch_create_race` test
        // flaked ~50%). A fast git op (the common case — rev-parse / branch /
        // status are sub-100ms) now returns within a couple ms, matching
        // `.output()` latency; a genuinely slow op backs off to a cheap 50ms poll.
        let start = std::time::Instant::now();
        let mut poll = Duration::from_millis(1);
        loop {
            match child.try_wait() {
                // Normal exit: the child closed its pipe ends, so the readers
                // EOF; join them for the captured output.
                Ok(Some(status)) => {
                    let stdout = stdout_reader.join().unwrap_or_default();
                    let stderr = stderr_reader.join().unwrap_or_default();
                    return Ok(std::process::Output {
                        status,
                        stdout,
                        stderr,
                    });
                }
                Ok(None) if start.elapsed() >= timeout => {
                    // Kill BEFORE returning so the pipes close and the scope's
                    // implicit reader-join can complete (output discarded).
                    crate::process::kill_process_tree(child.id());
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("{label} timed out after {timeout:?}"),
                    ));
                }
                Ok(None) => {
                    std::thread::sleep(poll);
                    poll = (poll * 2).min(Duration::from_millis(50));
                }
                // try_wait itself failed (rare). Kill first — same reason as the
                // timeout path — then surface the error.
                Err(e) => {
                    crate::process::kill_process_tree(child.id());
                    let _ = child.wait();
                    return Err(e);
                }
            }
        }
    })
}

/// Architecture-14 W1.2: a structured failure from [`git_cmd`]. Distinguishes a
/// spawn/timeout failure (git never produced a status) from a non-zero exit (git
/// ran and rejected). Carries the exit code + trimmed stderr so a caller that
/// branched on `output.status.code()` / stderr keeps the same information —
/// migration preserves error-branch semantics, only the shape is more structured.
#[derive(Debug)]
pub(crate) enum GitError {
    /// git failed to spawn, or the bounded wait errored (incl. `TimedOut`).
    Spawn(std::io::Error),
    /// git ran but exited non-zero. `code` is `None` for a signal-kill.
    NonZero { code: Option<i32>, stderr: String },
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::Spawn(e) => write!(f, "git spawn failed: {e}"),
            GitError::NonZero { code, stderr } => write!(
                f,
                "git exited {}: {}",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                stderr
            ),
        }
    }
}

impl std::error::Error for GitError {}

/// W1.2: THE ergonomic entry point for a daemon-internal LOCAL git command.
/// Always `AGEND_GIT_BYPASS` + bounded by `LOCAL_GIT_TIMEOUT` (both via
/// [`git_bypass`]), returns **trimmed stdout** on success or a structured
/// [`GitError`] on spawn-failure / non-zero exit. A caller routed through this
/// CANNOT forget the bypass env or the timeout — that's what W1.2 makes
/// structurally impossible (enforced by a grep invariant). For a "did it
/// succeed?" check that discards the output, use [`git_ok`].
pub(crate) fn git_cmd(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    let out = git_bypass(cwd, args).map_err(GitError::Spawn)?;
    if !out.status.success() {
        return Err(GitError::NonZero {
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// W1.2: the boolean form of [`git_cmd`] — `true` iff git spawned AND exited 0.
/// Swallows the output and any spawn/timeout error (→ `false`), matching the
/// ubiquitous daemon idiom
/// `Command::new("git")…output().map(|o| o.status.success()).unwrap_or(false)`
/// that this absorbs (same bypass env, plus the `LOCAL_GIT_TIMEOUT` bound).
pub(crate) fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    git_bypass(cwd, args)
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Detect the default branch of a repository.
/// Reads `refs/remotes/origin/HEAD` → extracts branch name.
/// Falls back to "main" if detection fails.
pub fn default_branch(repo_dir: &Path) -> String {
    record_default_branch_call();

    let remote = primary_remote(repo_dir);
    let ref_path = format!("refs/remotes/{remote}/HEAD");
    // #1897: bounded (was an unbounded `.output()`) — a stuck local git falls
    // through to the fallback instead of hanging the daemon.
    if let Ok(o) = git_bypass_timeout(repo_dir, &["symbolic-ref", &ref_path], LOCAL_GIT_TIMEOUT) {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let prefix = format!("refs/remotes/{remote}/");
            return s.strip_prefix(&prefix).unwrap_or(&s).to_string();
        }
    }
    // CR-2026-06-14: no readable `refs/remotes/<remote>/HEAD` (no remote, or
    // origin/HEAD unset) — do NOT blindly assume "main". A repo whose true
    // default is e.g. `develop` would then misjudge merge state (a branch merged
    // into `develop` is not an ancestor of the wrong `main`). Fall back to the
    // repo's own current HEAD branch (the de-facto default of a local /
    // remote-less repo); a detached or unreadable HEAD finally yields "main".
    if let Ok(o) = git_bypass_timeout(
        repo_dir,
        &["symbolic-ref", "--short", "HEAD"],
        LOCAL_GIT_TIMEOUT,
    ) {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "main".to_string()
}

/// Detect the primary remote name.
/// Prefers `origin`; otherwise returns the first remote listed by `git remote`.
/// Falls back to "origin" if detection fails.
pub fn primary_remote(repo_dir: &Path) -> String {
    // #1897: bounded (was an unbounded `.output()`) — a stuck local git falls
    // through to the "origin" fallback instead of hanging the daemon.
    match git_bypass_timeout(repo_dir, &["remote"], LOCAL_GIT_TIMEOUT) {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            if s.lines().any(|remote| remote == "origin") {
                "origin".to_string()
            } else {
                s.lines().next().unwrap_or("origin").to_string()
            }
        }
        _ => "origin".to_string(),
    }
}

/// #2481: scrub agent-session env that leaks into `cargo test` when the suite is
/// run from inside an active agent shell (where `AGEND_INSTANCE_NAME` etc. are
/// set). Without this, every bare `Command::new("git")` in a test inherits the
/// agent env, so the `agend-git` shim treats the test as an operator command,
/// strips its `-C <tmp>` override, and reroutes the call into the agent's BOUND
/// worktree — leaving stray `init` commits (`t <t@t>`) on the real branch.
///
/// Runs once at test-binary LOAD, before any `#[test]` and while the process is
/// still single-threaded — the only point where mutating process-global env is
/// race-free (the reason `remove_var` is `unsafe`). This makes the documented
/// `env -u AGEND_INSTANCE_NAME cargo test` workaround automatic + permanent, and
/// fixes ALL ~200 naked git call sites at the root rather than per-site.
#[cfg(test)]
#[ctor::ctor(unsafe)]
fn _scrub_agent_session_env_at_test_load_2481() {
    // SAFETY: a `#[ctor]` runs before `main` on a single thread, so this
    // process-global env mutation cannot race another thread.
    unsafe {
        for key in [
            "AGEND_INSTANCE_NAME",
            "AGEND_REAL_GIT",
            "AGEND_GIT_BYPASS_AGENT",
            "AGEND_GIT_BYPASS_UNTIL",
        ] {
            std::env::remove_var(key);
        }
    }
}

#[cfg(test)]
thread_local! {
    static DEFAULT_BRANCH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_default_branch_call() {
    DEFAULT_BRANCH_CALLS.with(|calls| calls.set(calls.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn record_default_branch_call() {}

#[cfg(all(test, unix))]
pub(crate) fn test_default_branch_calls() -> usize {
    DEFAULT_BRANCH_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Spawn sites deliberately left WITHOUT `.no_window()`, each with the reason
    /// it is exempt. Keep this list tiny — every entry is a place the operator can
    /// still get a window flash.
    ///
    /// `src/bin/agend-git.rs`: the `agend-git` SHIM binary, not the daemon. It is
    /// invoked in the FOREGROUND by an agent's own `git`, inherits that caller's
    /// console, and must keep git's stdio behaviour (pager, credential prompts)
    /// intact. It allocates no window of its own, so the flag would buy nothing
    /// and could change interactive git behaviour.
    const NO_WINDOW_EXEMPT_FILES: &[&str] = &["src/bin/agend-git.rs"];

    /// The spawn-site scan below cannot see INSIDE [`spawn_group_bounded`]: a site
    /// that routes through it counts as covered, so silently dropping a bit from
    /// the shared flags would leave that scan green while every `git_bypass*` call
    /// went back to flashing a window. This pins both bits at the choke point.
    ///
    /// The two bits are NOT interchangeable and neither is redundant:
    ///   * CREATE_NEW_PROCESS_GROUP — the timeout kill path resolves the child's
    ///     process group; without isolation it resolves to the DAEMON's own group
    ///     and kills the daemon.
    ///   * CREATE_NO_WINDOW — no visible console window.
    ///
    /// Dropping the first is a self-inflicted daemon kill on any git timeout;
    /// dropping the second is the 2026-09-06 flashing-window report.
    #[cfg(windows)]
    #[test]
    fn shared_creation_flags_keep_both_the_kill_bit_and_the_no_window_bit() {
        let f = no_window_flags();
        assert_eq!(
            f & CREATE_NEW_PROCESS_GROUP,
            CREATE_NEW_PROCESS_GROUP,
            "lost CREATE_NEW_PROCESS_GROUP: a git timeout would now kill the daemon itself"
        );
        assert_eq!(
            f & CREATE_NO_WINDOW,
            CREATE_NO_WINDOW,
            "lost CREATE_NO_WINDOW: every git/gh call flashes a console window again"
        );
    }

    /// ★ Invariant (2026-09-06): every PRODUCTION `git`/`gh` spawn site either
    /// carries `.no_window()` or goes through [`spawn_group_bounded`], which sets
    /// the flag itself.
    ///
    /// Why this must be MECHANICAL and cannot be left to review: omitting the flag
    /// breaks NOTHING any other check can see. It compiles, the tests pass, the
    /// feature works, and on Linux CI the failure mode does not exist at all. The
    /// only symptom is on the operator's Windows desktop — a console window
    /// flashing and stealing focus once per spawn. The daemon's per-tick sweeps
    /// run several git ops per branch per pass, which is how this reached 1-2
    /// flashes PER SECOND, continuously, before it was reported.
    ///
    /// ⛔ Deleting this test does not simplify anything — it removes the only thing
    /// standing between a new spawn site and that symptom coming back.
    #[test]
    fn every_prod_git_or_gh_spawn_site_suppresses_the_console_window() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        // A scan that found nothing would report zero violations and read as a
        // PASS. Pin the population so a broken walk fails loudly instead.
        assert!(
            files.len() > 50,
            "walk found only {} files - the scan itself is broken",
            files.len()
        );

        let mut violations = Vec::new();
        for f in &files {
            let rel = f
                .strip_prefix(env!("CARGO_MANIFEST_DIR"))
                .unwrap_or(f)
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            // Test files spawn git to BUILD fixtures; a flash during `cargo test`
            // is noise, not an operator-facing defect, and they are not shipped.
            if rel.contains("tests") || rel.contains("review_repro") {
                continue;
            }
            if NO_WINDOW_EXEMPT_FILES.iter().any(|e| rel.ends_with(e)) {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(f) else {
                continue;
            };
            let lines: Vec<&str> = src.lines().collect();
            // Only the production half of the file: everything from the first
            // `#[cfg(test)]` onward is test scaffolding.
            let cut = lines
                .iter()
                .position(|l| l.contains("#[cfg(test)]"))
                .unwrap_or(lines.len());
            for (i, line) in lines.iter().take(cut).enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if !(line.contains(r#"Command::new("git")"#)
                    || line.contains(r#"Command::new("gh")"#))
                {
                    continue;
                }
                if line.contains(".no_window()") {
                    continue;
                }
                // `let mut cmd = Command::new(..);` with `cmd.no_window()` or a
                // hand-off to `spawn_group_bounded` on a following line.
                //
                // ⚠️ The window MUST stop at the next `Command::new(` — 2026-09-06
                // a mutation test caught the first version of this scan passing
                // with a flag deliberately deleted, because the NEXT spawn site
                // nine lines below still had one and a flat 25-line lookahead
                // swept it in. A scan that cannot fail is worse than no scan: it
                // tells the next reader something is guarded when nothing is.
                let mut end = i + 1;
                let hard_stop = (i + 25).min(cut);
                while end < hard_stop && !lines[end].contains("Command::new(") {
                    end += 1;
                }
                let window = lines[i..end].join(" ");
                if window.contains(".no_window()") || window.contains("spawn_group_bounded") {
                    continue;
                }
                violations.push(format!("{}:{}", rel, i + 1));
            }
        }
        assert!(
            violations.is_empty(),
            "these git/gh spawn sites would flash a console window on Windows; add .no_window() (see NoWindowExt) or route through spawn_group_bounded: {:?}",
            violations
        );
    }

    /// A real, isolated git repo (one empty commit on `main`), built through the
    /// shim bypass so a fleet-agent test run isn't ChdirPass'd (#1463).
    fn tmp_repo(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static C: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agend-gitcmd-{}-{}-{}",
            tag,
            std::process::id(),
            C.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            std::process::Command::new("git")
                .env("AGEND_GIT_BYPASS", "1")
                .args(&args)
                .current_dir(&dir)
                .output()
                .unwrap();
        }
        dir
    }

    /// W1.2 §3.9: `git_cmd` returns TRIMMED stdout on success, a structured
    /// `GitError::NonZero` (with code + stderr) on a non-zero exit, and never
    /// leaks the bypass-env / timeout wiring to the caller.
    #[test]
    fn git_cmd_trims_stdout_and_structures_errors_w1_2() {
        let repo = tmp_repo("ok");
        // Success → trimmed (no trailing newline).
        let head = git_cmd(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(head, "main", "stdout must be trimmed, no newline");
        // Non-zero exit → structured NonZero, code present, stderr captured.
        let err = git_cmd(&repo, &["rev-parse", "definitely-no-such-ref"]).unwrap_err();
        match err {
            GitError::NonZero { code, stderr } => {
                assert_eq!(code, Some(128), "git's usage/ref error exit code");
                assert!(!stderr.is_empty(), "stderr captured for the caller");
            }
            GitError::Spawn(e) => panic!("expected NonZero, got spawn error: {e}"),
        }
        std::fs::remove_dir_all(&repo).ok();
    }

    /// W1.2 §3.9: `git_ok` is `true` on exit-0, `false` on non-zero — the
    /// boolean idiom this absorbs.
    #[test]
    fn git_ok_reflects_exit_status_w1_2() {
        let repo = tmp_repo("bool");
        assert!(
            git_ok(&repo, &["rev-parse", "--git-dir"]),
            "valid repo → true"
        );
        assert!(
            !git_ok(&repo, &["rev-parse", "definitely-no-such-ref"]),
            "non-zero exit → false"
        );
        // A non-repo dir → git errors → false (matches the `.unwrap_or(false)` idiom).
        let nonrepo =
            std::env::temp_dir().join(format!("agend-gitcmd-nonrepo-{}", std::process::id()));
        std::fs::create_dir_all(&nonrepo).ok();
        assert!(
            !git_ok(&nonrepo, &["rev-parse", "--git-dir"]),
            "non-repo → false"
        );
        std::fs::remove_dir_all(&repo).ok();
        std::fs::remove_dir_all(&nonrepo).ok();
    }

    // #1897 §3.9: the timeout + process-group-kill mechanism, driven by `sleep`
    // stubs (unix). The git path is `spawn_group_bounded` with `git` as the
    // binary, so these exercise the exact prod loop/kill.

    #[test]
    #[cfg(unix)]
    fn spawn_group_bounded_times_out_within_slack_1897() {
        // A slow stub sleeps 30s; a 1s bound must return Err(TimedOut) fast,
        // NOT hang for 30s (the daemon-hang root cause #1893/RC1).
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        let start = std::time::Instant::now();
        let res = spawn_group_bounded(cmd, "sleep 30", Duration::from_secs(1));
        let elapsed = start.elapsed();
        let err = res.expect_err("slow stub must time out, not hang");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        // 1s timeout + kill grace (500ms) + poll slack — well under the 30s sleep.
        assert!(
            elapsed < Duration::from_secs(5),
            "must return shortly after the timeout, took {elapsed:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn spawn_group_bounded_fast_command_unaffected_1897() {
        // A fast command completes normally and returns its captured Output —
        // the timeout path must not perturb the success path.
        let cmd = std::process::Command::new("true");
        let out = spawn_group_bounded(cmd, "true", Duration::from_secs(10))
            .expect("fast command must return Ok");
        assert!(out.status.success(), "fast command exits 0 with Output");
    }

    #[test]
    #[cfg(unix)]
    fn spawn_group_bounded_preserves_caller_env_no_bypass_1899() {
        // #1899: NON-bypass prod sites (e.g. ci/mod's cleanup worktree-remove)
        // pass a BARE Command. spawn_group_bounded must NOT inject
        // AGEND_GIT_BYPASS — it only adds the bound + process-group kill, leaving
        // the caller's env/bypass behaviour intact (the bypass env is set ONLY by
        // git_bypass_timeout, never here).
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg("printf 'bypass=[%s]' \"$AGEND_GIT_BYPASS\"");
        let out = spawn_group_bounded(cmd, "sh env-probe", Duration::from_secs(10))
            .expect("fast command must return Ok");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout, "bypass=[]",
            "spawn_group_bounded must not inject AGEND_GIT_BYPASS (caller env preserved)"
        );
    }

    #[test]
    #[cfg(unix)]
    fn spawn_group_bounded_kills_whole_process_group_1897() {
        // The stub backgrounds a grandchild `sleep` (same process group, no
        // setsid), records its pid, then blocks. On timeout the process-group
        // kill must reap the GRANDCHILD too — not just the immediate child.
        let pidfile =
            std::env::temp_dir().join(format!("agend-1897-pgkill-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(format!(
            "sleep 30 & echo $! > {}; sleep 30",
            pidfile.display()
        ));
        let res = spawn_group_bounded(cmd, "sh tree", Duration::from_secs(2));
        assert!(res.is_err(), "blocking stub must time out");
        // kill_process_tree does SIGTERM → 500ms grace → SIGKILL synchronously
        // before returning; a little extra slack lets the OS finish reaping.
        std::thread::sleep(Duration::from_millis(800));
        let gpid: u32 = std::fs::read_to_string(&pidfile)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("pid parses");
        assert!(
            !crate::process::is_pid_alive(gpid),
            "grandchild (pid {gpid}) must be reaped by the process-group kill"
        );
        let _ = std::fs::remove_file(&pidfile);
    }

    #[test]
    #[cfg(unix)]
    fn spawn_group_bounded_drains_large_output_no_deadlock_cr20260614() {
        // CR-2026-06-14 #5 (r2 reject): a child that writes MORE than one OS pipe
        // buffer (macOS ~16KB, non-growing) must NOT deadlock. With a poll loop
        // that only `try_wait()`s and reads after exit, the child blocks in
        // write() once the buffer fills, never exits, and is false-timeout-killed
        // at the deadline — exactly what would have hung `gh api .../compare`
        // (multi-MB diff JSON) in merge_freshness. Emit 256KB (16× a macOS pipe
        // buffer) and require it ALL back, exit-0, well under the bound.
        let bytes = 256 * 1024;
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!("yes 0123456789abcde | head -c {bytes}"));
        let start = std::time::Instant::now();
        let out = spawn_group_bounded(cmd, "big stdout", Duration::from_secs(10))
            .expect("large-output child must complete, not deadlock + false-timeout");
        assert!(out.status.success(), "child exits 0");
        assert_eq!(
            out.stdout.len(),
            bytes,
            "every byte drained (no truncation)"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "must finish well under the 10s bound (no deadlock), took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn default_branch_fallback_when_no_repo() {
        let fake = std::env::temp_dir().join("no-repo-690");
        std::fs::create_dir_all(&fake).ok();
        assert_eq!(default_branch(&fake), "main");
        std::fs::remove_dir_all(&fake).ok();
    }

    #[test]
    fn primary_remote_fallback_when_no_repo() {
        let fake = std::env::temp_dir().join("no-remote-690");
        std::fs::create_dir_all(&fake).ok();
        assert_eq!(primary_remote(&fake), "origin");
        std::fs::remove_dir_all(&fake).ok();
    }

    #[test]
    fn primary_remote_prefers_origin_over_alphabetically_first_contributor_s1() {
        let repo = tmp_repo("primary-origin");
        for (name, url) in [
            ("blackhorseya", "https://example.invalid/contributor.git"),
            ("origin", "https://example.invalid/canonical.git"),
        ] {
            let out = std::process::Command::new("git")
                .env("AGEND_GIT_BYPASS", "1")
                .args(["remote", "add", name, url])
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success());
        }

        assert_eq!(
            primary_remote(&repo),
            "origin",
            "an alphabetically earlier contributor remote must not replace canonical origin"
        );
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn default_branch_strips_only_remote_prefix_preserving_inner_slashes() {
        // Drive the REAL `default_branch` against a git fixture whose
        // `refs/remotes/origin/HEAD` points to a slash-containing branch. The
        // earlier version of this test re-implemented `strip_prefix` inline and
        // never called `default_branch`, so a regression in the prod parse (e.g.
        // `split('/').last()`, which would yield "2026") would not be caught.
        let repo = tmp_repo("slashed-default");
        for args in [
            // A remote-tracking ref whose name itself contains a slash.
            vec!["update-ref", "refs/remotes/origin/release/2026", "HEAD"],
            // origin/HEAD → that slashed branch (what `default_branch` reads).
            vec![
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release/2026",
            ],
        ] {
            std::process::Command::new("git")
                .env("AGEND_GIT_BYPASS", "1")
                .args(&args)
                .current_dir(&repo)
                .output()
                .unwrap();
        }
        assert_eq!(
            default_branch(&repo),
            "release/2026",
            "default_branch must strip only the `refs/remotes/<remote>/` prefix, \
             preserving slashes inside the branch name"
        );
        std::fs::remove_dir_all(&repo).ok();
    }
}
