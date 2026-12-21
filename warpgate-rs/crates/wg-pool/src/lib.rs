//! The instance pool: lifecycle, Round-Robin scheduling, sticky sessions and
//! health checking.
//!
//! Mirrors Go `internal/pool`. The scheduling rules that are easy to get wrong
//! and are pinned by tests:
//!
//! * **Round-Robin only picks `running` instances.** The v11.0 fix means
//!   `unknown` health is NOT excluded — the old rule (`health == healthy`
//!   only) silently shrank the pool by ~30% because 29 of 100 instances sat in
//!   `unknown` forever.
//! * **Sticky sessions bind to an instance for `sticky_minutes`** and are
//!   cleaned both periodically (`session_cleanup_interval`) and lazily on
//!   `acquire`.
//! * **A sticky entry pointing at a non-running instance is ignored**, so a
//!   crashed instance does not strand a session.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;
use wg_config::Config;
use wg_core::status;
use wg_store::Meta;
use wg_tunnel::{Tunnel, TunnelError};

/// One instance: an account + a tunnel + its SOCKS5 listeners.
///
/// `Debug` is hand-written because the dial function is not `Debug`.
pub struct Instance {
    pub index: i64,
    pub dir: std::path::PathBuf,
    meta: RwLock<Meta>,
    pub tunnel: Tunnel,
    /// SOCKS5 port in credential mode (`base_port + index`).
    pub port: i64,
    /// SOCKS5 port in whitelist mode (`base_port + offset + index`).
    pub whitelist_port: i64,
    /// Last known exit IPv6.
    /// The address the tunnel is observed to exit from, probed at start.\n    /// The address the tunnel is observed to exit from, probed at start.
    pub last_exit_ipv6: RwLock<String>,
    /// The IPv4 address seen through the tunnel. Cloudflare NATs this, so it
    /// is shared between accounts and only proves connectivity.
    pub last_exit_ipv4: RwLock<String>,
    /// Last CF 403 counter and check count, for the rotate heuristic.
    pub cf_403_count: std::sync::atomic::AtomicI64,
    pub cf_check_count: std::sync::atomic::AtomicI64,
    /// Consecutive failures, for the reconnect backoff.
    pub fail_streak: std::sync::atomic::AtomicU32,
    /// When the last *counted* failure happened, in wall-clock millis.
    ///
    /// Failures inside one sweep round are one observation, not two: the sweep
    /// probes concurrently now, and `start`/`rebuild` also probe on demand, so
    /// "two failures in a row" has to mean "two rounds apart" rather than "the
    /// function was called twice".
    pub last_fail_at: std::sync::atomic::AtomicI64,
    /// When this instance's engine was last restarted, in wall-clock millis.
    ///
    /// A restarted tunnel spends its first seconds in the CONNECT-IP handshake;
    /// counting a probe from that window as a failure restarted the same
    /// instance until it gave up.
    pub last_restart_at: std::sync::atomic::AtomicI64,
    /// Consecutive sweeps in which the socket/socket-count watchdog tripped.
    ///
    /// One round above the threshold can be a burst of real traffic; two rounds
    /// means something is stuck, and only then is a recycle worth the outage.
    pub leak_streak: std::sync::atomic::AtomicU32,
    /// When the last successful probe happened, in wall-clock millis.
    pub last_ok_at: std::sync::atomic::AtomicI64,
    /// Consecutive *connection* failures reported by clients. Two in a row
    /// means the engine is wedged and gets restarted.
    pub conn_fail_count: std::sync::atomic::AtomicI64,
    /// The last HTTP status a client reported for this exit.
    pub cf_last_code: RwLock<i64>,
    /// The outbound dial for this instance's SOCKS5 listeners.
    ///
    /// Listeners read this slot per connection (see [`Manager::live_dial`]),
    /// so replacing it takes effect on the next request without rebinding.
    dial: RwLock<Option<wg_tunnel::DialFn>>,
    /// The SOCKS5 listener tasks.
    ///
    /// Bound once per instance and kept across data-plane restarts: the
    /// listener reads `dial` per connection, so rebuilding the tunnel does not
    /// need to rebind (which would fail with `EADDRINUSE` against our own
    /// socket). Aborting these on stop/delete is what actually frees the port —
    /// dropping the `Instance` alone never did, so a stopped instance kept
    /// accepting TCP with no tunnel behind it.
    /// Also serializes setup/teardown, so a concurrent repair cannot race a
    /// bind and mistake its own socket for an external `EADDRINUSE`.
    listeners: tokio::sync::Mutex<Vec<ListenerTask>>,
    /// Set only after all configured SOCKS ports are bound and reachable.
    /// Tunnel health alone is insufficient: it can be healthy while a proxy
    /// listener has exited or could not bind.
    listeners_ready: std::sync::atomic::AtomicBool,
}

struct ListenerTask {
    port: i64,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Instance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Instance")
            .field("index", &self.index)
            .field("port", &self.port)
            .field("whitelist_port", &self.whitelist_port)
            .field("status", &self.status_now())
            .finish_non_exhaustive()
    }
}

impl Instance {
    /// The current status string.
    pub async fn status(&self) -> String {
        self.meta.read().await.status.clone()
    }

    /// A synchronous status read for the scheduler hot path.
    ///
    /// Uses `try_read`: if a writer holds the lock the instance is mid-update,
    /// which is transient, so the last known value is good enough for a
    /// scheduling decision.
    pub fn status_now(&self) -> String {
        match self.meta.try_read() {
            Ok(m) => m.status.clone(),
            Err(_) => status::UNHEALTHY.to_string(),
        }
    }

    pub async fn is_running(&self) -> bool {
        self.status().await == status::RUNNING
    }

    pub fn is_running_now(&self) -> bool {
        self.status_now() == status::RUNNING
            && self.listeners_ready.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn is_healthy(&self) -> bool {
        // `unknown` counts as schedulable; only `unhealthy` is excluded.
        self.is_running().await && self.status().await != status::UNHEALTHY
    }

    pub fn is_healthy_now(&self) -> bool {
        // `status_now` already returns a single status string, so comparing it
        // against both RUNNING and UNHEALTHY was tautological: whenever the
        // first test passed the second was trivially true. What actually
        // matters is "running and not demoted by the probe loop".
        let s = self.status_now();
        s == status::RUNNING
            && self.listeners_ready.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn dedicated(&self) -> bool {
        self.meta.read().await.dedicated
    }

    /// Snapshot of the metadata, for the API layer.
    pub async fn meta(&self) -> Meta {
        self.meta.read().await.clone()
    }

    /// Update the status in memory and on disk.
    pub async fn set_status(&self, new_status: &str) {
        {
            let mut m = self.meta.write().await;
            m.status = new_status.to_string();
        }
        let snapshot = self.meta.read().await.clone();
        let _ = snapshot.write(&self.dir);
    }

    /// A synchronous read of the installed dial, for the listener setup path.
    pub fn dial_now(&self) -> Option<wg_tunnel::DialFn> {
        self.dial.try_read().ok().and_then(|d| d.clone())
    }
}

/// A dial that always fails, used when no tunnel is attached yet.
pub fn stub_dial() -> wg_tunnel::DialFn {
    std::sync::Arc::new(|_target| {
        Box::pin(async {
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "隧道未启动",
            ))
        })
    })
}

/// Per-day operation counters for the console's overview page.
#[derive(Default, Clone, serde::Serialize)]
pub struct UsageDay {
    pub acquires: i64,
    pub sticky: i64,
    pub releases: i64,
    pub reports: i64,
    pub rotates: i64,
    pub binds: i64,
    pub unbinds: i64,
}

/// What the health sweep has been doing, for the console and for alerts.
///
/// The probe loop used to be invisible: `unhealthy` was the only symptom, and
/// that number lags by whole rounds. A sweep that overruns its own interval is
/// the failure mode that hid for months, so the duration is reported next to
/// the interval.
#[derive(Default)]
pub struct ProbeStats {
    pub sweeps: std::sync::atomic::AtomicU64,
    pub probes: std::sync::atomic::AtomicU64,
    pub failures: std::sync::atomic::AtomicU64,
    pub restarts: std::sync::atomic::AtomicU64,
    pub confirms: std::sync::atomic::AtomicU64,
    /// Wall-clock millis of the last sweep's start.
    pub last_sweep_at: std::sync::atomic::AtomicI64,
    /// Duration of the last sweep, in millis.
    pub last_sweep_ms: std::sync::atomic::AtomicI64,
    /// Instances probed in the last sweep.
    pub last_sweep_probes: std::sync::atomic::AtomicU64,
}

/// What `dedupe_exit_ips` did to one instance.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DedupeOutcome {
    pub index: i64,
    /// Exit address before the attempt.
    pub before: String,
    /// Exit address afterwards (unchanged when skipped or dry-run).
    pub after: String,
    /// `dry_run` / `restarted` / `rebuilt` / `skipped_dedicated` / `skipped_missing` / `failed`
    pub action: String,
    /// Whether the instance ended up with an address nobody else reports.
    pub unique: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A sticky-session binding.
#[derive(Debug, Clone)]
pub struct StickyEntry {
    pub index: i64,
    pub expires_at: Instant,
}

/// The pool.
pub struct Manager {
    cfg: Arc<Config>,
    base: std::path::PathBuf,
    instances: RwLock<HashMap<i64, Arc<Instance>>>,
    rr: RwLock<usize>,
    sticky: RwLock<HashMap<String, StickyEntry>>,
    /// `date -> counters`, for `/api/usage`.
    usage: RwLock<HashMap<String, UsageDay>>,
    /// Bounds concurrent cold creates.
    sem: Arc<tokio::sync::Semaphore>,
    /// Injectable create action, so tests can avoid the network.
    create_fn: RwLock<Option<CreateFn>>,
    /// Rotating start offset for the health sweep, so a large pool is covered
    /// evenly instead of always probing the lowest indexes.
    probe_cursor: std::sync::atomic::AtomicUsize,
    /// Live `resident_count`. Kept separate from the immutable `cfg` so the API
    /// can change it without rebuilding the Manager; `RESIDENT_UNSET` means
    /// "fall back to cfg.resident_count".
    resident_override: std::sync::atomic::AtomicI64,
    /// Live `max_instances`, same idea as `resident_override`.
    ///
    /// `POST /api/config` serialises the *startup* `cfg`, merges the patch into
    /// it and validates `resident_count <= max_instances`. Without a live
    /// override, raising the ceiling and the count in one request always
    /// failed validation (the patch was checked against the old 200), and
    /// raising `max_instances` alone silently reverted on the next request
    /// because the merge started from the stale value again. Measured
    /// 2026-11-20: `{"resident_count":234,"max_instances":250}` reported
    /// `resident_count: 234` in one response and then `超出范围 [0,200]` on the
    /// next, with the runtime stuck at 191.
    max_instances_override: std::sync::atomic::AtomicI64,
    /// Where this Manager was loaded from, so config edits can be written back.
    /// A relative path would resolve against the process CWD, which is not
    /// where the service file points.
    config_path: std::path::PathBuf,
    /// The live whitelist, when it differs from the one in `cfg`.
    ///
    /// `cfg` is an immutable `Arc<Config>` cloned at construction, but the
    /// whitelist is edited at runtime through `/api/whitelist`. Without this
    /// slot, instances attached *after* an edit (a restart, a new instance)
    /// would rebuild their listeners from the boot-time list and silently
    /// reject the IPs the operator just added.
    live_whitelist: RwLock<Option<Vec<String>>>,
    /// What the health sweep is actually doing. See [`ProbeStats`].
    pub probe_stats: ProbeStats,
    /// Indexes the operator stopped on purpose (`meta.json: paused`).
    ///
    /// Kept in memory and persisted in `meta.json`: the reconcile loop asks on
    /// every pass, and re-reading 1000 meta files each minute (plus on every
    /// `/api/stats` poll) is not a thing this process should do.
    paused: RwLock<std::collections::HashSet<i64>>,
    /// Parsed whitelist, shared with every SOCKS listener.
    ///
    /// A single `Arc` for the whole pool: each listener holds a clone and reads
    /// it per connection, so an edit is visible to every port at once without
    /// touching a socket.
    nets: Arc<std::sync::RwLock<Vec<ipnet::IpNet>>>,
}

/// Sentinel for "not overridden".
const RESIDENT_UNSET: i64 = i64::MIN;

/// How long a tunnel may sit mid-rebuild and still be exempt from a failed
/// probe.
///
/// A rebuild is four CONNECT-IP attempts with backoff — normally well under
/// 10 s, worst case around 30 s. Anything longer is a tunnel that is not coming
/// back, and the sweep has to be allowed to say so.
const REBUILD_EXEMPT: Duration = Duration::from_secs(120);

/// Most engine restarts one sweep round may perform.
///
/// A restart is a full CONNECT-IP handshake plus a verification probe. When a
/// whole block of instances dies at once (observed: 12 of 13 ports in the
/// low-index range), restarting all of them in a row would both stall the sweep
/// and hand Cloudflare a burst it answers with stream resets. The rest keep
/// their `fail_streak` and are repaired over the following rounds.
const MAX_RESTARTS_PER_SWEEP: usize = 20;

/// A create action: build an instance at `idx` without touching Cloudflare.
pub type CreateFn = Arc<
    dyn Fn(
            i64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::result::Result<(), String>> + Send>,
        > + Send
        + Sync,
>;

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error("无可用代理")]
    NoAvailableProxy,
    #[error("实例 {0} 不存在")]
    NotFound(i64),
    #[error("实例 {0} 操作失败: {1}")]
    InstanceError(i64, String),
    #[error("配置: {0}")]
    Config(String),
    #[error("隧道: {0}")]
    Tunnel(String),
}

impl From<TunnelError> for PoolError {
    fn from(e: TunnelError) -> Self {
        PoolError::Tunnel(e.to_string())
    }
}

impl From<wg_store::StoreError> for PoolError {
    fn from(e: wg_store::StoreError) -> Self {
        PoolError::Tunnel(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, PoolError>;

impl Manager {
    /// A pool rooted at `base` with the given config.
    pub fn new(cfg: Arc<Config>, base: std::path::PathBuf) -> Self {
        Self::with_config_path(cfg, base, std::path::PathBuf::from("config.json"))
    }

    /// Construct a Manager that knows where its config file lives.
    ///
    /// Needed so runtime edits (whitelist, resident count) are written back to
    /// the file the service actually loaded rather than to `./config.json`.
    pub fn with_config_path(
        cfg: Arc<Config>,
        base: std::path::PathBuf,
        config_path: std::path::PathBuf,
    ) -> Self {
        let permits = cfg.max_concurrent_create.max(1) as usize;
        // Parse the boot list once; `set_whitelist` swaps the contents in place
        // so every listener sees the change without rebinding.
        let nets = wg_socks::parse_whitelist(&cfg.ip_whitelist).unwrap_or_default();
        // One scan at start-up so an operator stop survives a process restart.
        let paused = scan_paused(&base);
        if !paused.is_empty() {
            tracing::info!(paused = paused.len(), "启动时发现人工停止的实例");
        }
        Self {
            cfg,
            base,
            instances: RwLock::new(HashMap::new()),
            rr: RwLock::new(0),
            sticky: RwLock::new(HashMap::new()),
            usage: RwLock::new(HashMap::new()),
            sem: Arc::new(tokio::sync::Semaphore::new(permits)),
            create_fn: RwLock::new(None),
            probe_cursor: std::sync::atomic::AtomicUsize::new(0),
            resident_override: std::sync::atomic::AtomicI64::new(RESIDENT_UNSET),
            max_instances_override: std::sync::atomic::AtomicI64::new(RESIDENT_UNSET),
            config_path,
            live_whitelist: RwLock::new(None),
            probe_stats: ProbeStats::default(),
            paused: RwLock::new(paused),
            nets: Arc::new(std::sync::RwLock::new(nets)),
        }
    }

    /// The whitelist in force right now (runtime edit wins over the boot copy).
    pub async fn whitelist(&self) -> Vec<String> {
        match self.live_whitelist.read().await.as_ref() {
            Some(v) => v.clone(),
            None => self.cfg.ip_whitelist.clone(),
        }
    }

    /// Whether whitelist mode is active, without cloning the entries.
    async fn whitelist_enabled(&self) -> bool {
        match self.live_whitelist.read().await.as_ref() {
            Some(v) => !v.is_empty(),
            None => !self.cfg.ip_whitelist.is_empty(),
        }
    }

    /// The parsed whitelist, shared with every listener.
    ///
    /// One lock for the whole pool: the SOCKS server reads it per connection,
    /// so `/api/whitelist` can swap the networks in place. Rebuilding the
    /// listeners instead lost the bind race on half the pool (see
    /// `Server::whitelist`).
    fn whitelist_nets(&self) -> Arc<std::sync::RwLock<Vec<ipnet::IpNet>>> {
        self.nets.clone()
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The effective `resident_count`, honouring a runtime override.
    pub fn resident(&self) -> i64 {
        let v = self
            .resident_override
            .load(std::sync::atomic::Ordering::Relaxed);
        if v == RESIDENT_UNSET {
            self.cfg.resident_count
        } else {
            v
        }
    }

    /// Change `resident_count` at runtime and reconcile the pool.
    ///
    /// Only this field is overridable: everything else in `Config` is read when
    /// listeners are built, so applying it live would leave half-applied state.
    /// Returns how many instances were started or stopped.
    pub async fn set_resident(&self, n: i64) -> Result<usize> {
        if n < 0 {
            return Err(PoolError::Config("resident_count 不能为负".into()));
        }
        let cap = self.max_instances();
        if cap > 0 && n > cap {
            return Err(PoolError::Config(format!(
                "resident_count={n} 超出 max_instances={cap}"
            )));
        }
        self.resident_override
            .store(n, std::sync::atomic::Ordering::Relaxed);
        self.reconcile_resident().await
    }

    /// The effective `max_instances`, honouring a runtime override.
    pub fn max_instances(&self) -> i64 {
        let v = self
            .max_instances_override
            .load(std::sync::atomic::Ordering::Relaxed);
        if v == RESIDENT_UNSET {
            self.cfg.max_instances
        } else {
            v
        }
    }

    /// Raise/lower the live ceiling without touching the filesystem.
    ///
    /// Separate from `resident_count` so a caller can lift the cap first and
    /// only then grow into it — the two have to be settable in either order.
    pub fn set_max_instances(&self, n: i64) {
        self.max_instances_override
            .store(n, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn base(&self) -> &std::path::Path {
        &self.base
    }

    /// Inject a create action for tests (offline mode).
    pub async fn set_create_fn(&self, f: CreateFn) {
        *self.create_fn.write().await = Some(f);
    }

    // ------------------------------------------------------------- scheduling

    /// Round-Robin pick a running instance; `sticky` pins a session to one.
    ///
    /// Copied from Go `Acquire` (manager.go L423-460), including the part that
    /// only `StatusRunning` instances are eligible.
    /// Pick an instance for a session.
    ///
    /// `minutes` overrides the configured `sticky_minutes` for this one
    /// session. The API has always documented that parameter and echoed it
    /// back to callers, but it was never applied: a request asking for ten
    /// minutes silently got the default three, so the address was reclaimed
    /// while the caller was still using it.
    pub async fn acquire(
        &self,
        sticky: bool,
        session_id: &str,
        minutes: Option<u32>,
    ) -> Result<Arc<Instance>> {
        // Sticky hit: the same instance, if it is still running.
        if sticky && !session_id.is_empty() {
            let hit = {
                let map = self.sticky.read().await;
                map.get(session_id).and_then(|s| {
                    if Instant::now() < s.expires_at {
                        Some(s.index)
                    } else {
                        None // expired: fall through to a fresh pick
                    }
                })
            };
            if let Some(idx) = hit {
                let insts = self.instances.read().await;
                if let Some(i) = insts.get(&idx) {
                    if i.is_running_now() {
                        return Ok(i.clone());
                    }
                }
            }
        }

        // Round-Robin over the running instances, in index order.
        let insts = self.instances.read().await;
        let mut idxs: Vec<i64> = insts.keys().copied().collect();
        idxs.sort_unstable();
        let healthy: Vec<&Arc<Instance>> = idxs
            .iter()
            .filter_map(|i| insts.get(i))
            .filter(|i| i.is_running_now())
            .collect();

        if healthy.is_empty() {
            return Err(PoolError::NoAvailableProxy);
        }

        let mut rr = self.rr.write().await;
        let inst = healthy[*rr % healthy.len()].clone();
        *rr = rr.wrapping_add(1);
        drop(rr);

        if sticky && !session_id.is_empty() {
            let mins = minutes
                .map(|m| m as i64)
                .unwrap_or(self.cfg.sticky_minutes)
                .max(0) as u64;
            let expires = Instant::now() + Duration::from_secs(mins * 60);
            self.sticky
                .write()
                .await
                .insert(session_id.to_string(), StickyEntry {
                    index: inst.index,
                    expires_at: expires,
                });
        }

        Ok(inst)
    }

    /// Drop a sticky binding.
    pub async fn release(&self, session_id: &str) -> bool {
        self.sticky.write().await.remove(session_id).is_some()
    }

    /// How many sticky sessions are live.
    pub async fn sticky_active(&self) -> usize {
        let now = Instant::now();
        self.sticky
            .read()
            .await
            .values()
            .filter(|s| now < s.expires_at)
            .count()
    }

    /// Sweep expired sticky sessions.
    ///
    /// Called by `cleanup_loop`; `acquire` also does this lazily so a session
    /// that expires between sweeps still gets a fresh instance.
    pub async fn cleanup_sticky(&self) -> usize {
        let now = Instant::now();
        let mut map = self.sticky.write().await;
        let before = map.len();
        map.retain(|_, s| now < s.expires_at);
        before - map.len()
    }

    /// The periodic sticky-sweep loop.
    pub async fn cleanup_loop(&self, cancel: tokio_util::sync::CancellationToken) {
        let mut secs = self.cfg.session_cleanup_interval;
        if secs <= 0 {
            secs = 30;
        }
        let mut tick = tokio::time::interval(Duration::from_secs(secs as u64));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tick.tick() => {
                    let n = self.cleanup_sticky().await;
                    if n > 0 {
                        tracing::debug!("清理 {} 个过期粘性会话", n);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------- lifecycle

    /// Scan the instances directory and warm-start what is there, then create
    /// up to `resident_count`.
    pub async fn boot(&self, cancel: &tokio_util::sync::CancellationToken) {
        let mut idxs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.base) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.starts_with("warp-") {
                    continue;
                }
                if let Ok(i) = name["warp-".len()..].parse::<i64>() {
                    idxs.push(i);
                }
            }
        }
        idxs.sort_unstable();

        // `resident_count` is a ceiling, not just a target to top up to.
        //
        // This loop used to warm-start every directory it found and only then
        // compare against `resident_count`, which could never shrink anything:
        // 999 directories on disk meant 999 running engines even with
        // resident_count = 300, i.e. ~10.3 GB of RAM and ~10k threads on a
        // 16 GB box. The cap is applied here so a shrink actually takes effect
        // on the next start.
        let cap = self.cfg.max_instances.max(self.resident()).max(0) as usize;
        let limit = (self.resident().max(0) as usize).min(cap);
        if limit > 0 && idxs.len() > limit {
            tracing::warn!(
                found = idxs.len(),
                resident_count = self.resident(),
                "实例目录多于常驻上限，只启动前 {} 个（其余保留在磁盘，未删除）",
                limit
            );
            idxs.truncate(limit);
        }

        for i in &idxs {
            if cancel.is_cancelled() {
                return;
            }
            if let Err(e) = self.start_existing(*i).await {
                tracing::warn!("实例 warp-{} 暖启动失败: {}", i, e);
            }
        }

        let have = self.instances.read().await.len() as i64;
        let need = self.resident() - have;
        for _ in 0..need.max(0) {
            if cancel.is_cancelled() {
                return;
            }
            let idx = self.next_free_index().await;
            let _ = self.create(idx).await;
        }
    }

    /// The lowest index with no instance yet.
    async fn next_free_index(&self) -> i64 {
        let insts = self.instances.read().await;
        let mut i = 0;
        while insts.contains_key(&i) {
            i += 1;
        }
        i
    }

    /// Warm-start an instance whose directory already exists.
    ///
    /// Clears a persisted `stopped` status first. Every caller of this method
    /// wants the instance *running* — boot, `start_instance`, and pool growth —
    /// so a leftover `stopped` in `meta.json` must not veto it.
    ///
    /// That veto was a real bug: `resident_count` 40 -> 30 marks the tail as
    /// `stopped`, and growing back to 40 left those instances "stopped" on
    /// disk. `start_with_config` deliberately preserves that status, so the
    /// instances were registered but never attached — and because `boot` only
    /// attaches `all()`'s running entries, ten of them reported `stopped`
    /// forever while their ports stayed bound from an earlier pass. Measured
    /// 2026-11-18: `healthy 30/40` with indices 30-39 stuck, 11 stale
    /// `meta.json` files saying `stopped`.
    pub async fn start_existing(&self, idx: i64) -> Result<()> {
        let dir = wg_store::dir(&self.base, idx);
        if let Some(mut meta) = Meta::read(&dir)? {
            if meta.status == status::STOPPED {
                meta.status = status::RUNNING.to_string();
                meta.write(&dir)?;
            }
        }
        let Some(ucfg) = wg_store::UsqueConfig::read(&dir)? else {
            return Err(PoolError::InstanceError(idx, "缺少 usque.json".into()));
        };
        // Release the old listeners before rebinding.
        //
        // `start_with_config` reuses the existing `Instance`, and
        // `attach_dial` treats a non-empty listener list as "already bound"
        // and returns early. So a restart against a *live* listener kept the
        // stale one — bound to the dead tunnel — and the new tunnel was never
        // wired to a port. The port kept accepting SOCKS5 then failing with
        // "no connect request ack", while `/api/containers` reported healthy.
        // Measured 2026-11-19 on warp-0: 10010 accepted handshakes and never
        // relayed, plus `监听失败: Address already in use` on every restart
        // attempt.
        if let Some(inst) = self.get(idx).await {
            Self::close_listeners(&inst).await;
        }
        self.start_with_config(idx, ucfg, false).await.map(|_| ())
    }

    /// Cold-create: register an account, then start.
    pub async fn create(&self, idx: i64) -> Result<()> {
        let _permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| PoolError::InstanceError(idx, e.to_string()))?;

        // A registered account, or the injected test double.
        let ucfg = if let Some(f) = self.create_fn.read().await.clone() {
            if let Err(e) = f(idx).await {
                // A failed create must not leave a directory behind: `boot`
                // counts directories as live instances, so leftovers would
                // silently shrink the pool.
                let _ = wg_store::remove(&wg_store::dir(&self.base, idx));
                return Err(PoolError::InstanceError(idx, e));
            }
            match wg_store::UsqueConfig::read(&wg_store::dir(&self.base, idx)) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    let _ = wg_store::remove(&wg_store::dir(&self.base, idx));
                    return Err(PoolError::InstanceError(
                        idx,
                        "create_fn 未写 usque.json".into(),
                    ));
                }
                Err(e) => return Err(PoolError::from(e)),
            }
        } else {
            match self.register_account(idx).await {
                Ok(c) => c,
                Err(e) => {
                    let _ = wg_store::remove(&wg_store::dir(&self.base, idx));
                    return Err(e);
                }
            }
        };

        // Registering is not enough. `start_with_config` only books the
        // instance (no dial, no listeners); without the attach the pool counts
        // it as running while its port is never bound. `/api/create` on a
        // deleted index showed exactly that: healthy 120/120 with port 10092
        // permanently closed (2026-11-18, warp-82 after a re-registration).
        self.start_with_config(idx, ucfg, true).await?;
        self.attach_data_plane(idx).await;
        self.probe_one(idx).await;
        Ok(())
    }

    /// Register a fresh anonymous WARP account.
    ///
    /// The real implementation calls Cloudflare's API; that is a Phase-3 item
    /// alongside the QUIC client, so for now this reports that the engine is
    /// required.
    /// Probe the exit addresses of an instance, for the live test.
    pub async fn probe_exit_for_test(&self, idx: i64) -> Option<(String, String)> {
        let inst = self.get(idx).await?;
        let dial = inst.dial_now()?;
        let v6 = wg_tunnel::probe_exit(
            &dial,
            "https://api6.ipify.org",
            std::time::Duration::from_secs(20),
        )
        .await;
        Some(v6)
    }

    /// Registration entry point for the live test.
    ///
    /// Exposed rather than testing through `create` so the network call can be
    /// exercised without a tunnel or listeners.
    pub async fn register_for_test(&self, idx: i64) -> Result<wg_store::UsqueConfig> {
        self.register_account(idx).await
    }

    /// Register a fresh, anonymous WARP account and enroll a MASQUE key.
    ///
    /// Two API calls, in the order usque makes them:
    ///
    /// 1. `POST /reg` with no JWT — Cloudflare hands out an anonymous account
    ///    (id + token + a per-account `interface.addresses.v6`, which is the
    ///    identity this whole system sells).
    /// 2. `PATCH /reg/<id>` with a fresh P-256 public key — swaps the WireGuard
    ///    key for a MASQUE one and returns the endpoint + pinned public key.
    ///
    /// The private key is generated here and never leaves the process; only
    /// the public half goes to Cloudflare.
    async fn register_account(&self, idx: i64) -> Result<wg_store::UsqueConfig> {
        // 1. Anonymous account.
        let account = wg_tunnel::register("PC", "en_US", "")
            .await
            .map_err(|e| PoolError::InstanceError(idx, format!("注册失败: {e}")))?;

        let v4 = {
            let s = account.config.interface.addresses.v4.clone();
            if s.is_empty() { "172.16.0.2".to_string() } else { s }
        };
        let v6 = {
            let s = account.config.interface.addresses.v6.clone();
            if s.is_empty() {
                return Err(PoolError::InstanceError(
                    idx,
                    "注册响应缺少 IPv6 地址".into(),
                ));
            }
            s
        };

        // 2. A P-256 key for MASQUE. This is the credential the tunnel
        //    authenticates with, so it is generated fresh per instance.
        // `OsRng` must come from the same `rand_core` version p256 links against;
// the standalone crate is a different major and will not satisfy the bound.
        // Build the key from 32 raw bytes rather than `SigningKey::random`:
        // that constructor needs p256's `rand_core` feature, which would pull a
        // second RNG stack. `getrandom` is already a dependency and is the same
        // source the rest of the crate uses.
        let signing = {
            let mut seed = [0u8; 32];
            wg_core::random_bytes(&mut seed)
                .map_err(|e| PoolError::InstanceError(idx, format!("生成密钥失败: {e}")))?;
            p256::ecdsa::SigningKey::from_bytes(&seed.into())
                .map_err(|e| PoolError::InstanceError(idx, format!("私钥非法: {e}")))?
        };
        let private_b64 = {
            // SEC1 DER: what usque writes, and what `parse_private_key`
            // reads back. PKCS#8 would work here but not in usque, so the
            // same account could not be handed to the engine.
            let secret = p256::SecretKey::from(&signing);
            let der = secret
                .to_sec1_der()
                .map_err(|e| PoolError::InstanceError(idx, format!("导出私钥失败: {e}")))?;
            base64_encode(&der)
        };
        let spki = wg_tunnel::masque::public_key_spki_der(&signing);
        let pubkey_b64 = base64_encode(&spki);

        // 3. Enroll, which returns the endpoint and its pinned key.
        let enrolled = wg_tunnel::enroll_key(&account.id, &account.token, &pubkey_b64, "warpgate")
            .await
            .map_err(|e| PoolError::InstanceError(idx, format!("enroll 失败: {e}")))?;

        let peer = enrolled
            .config
            .peers
            .first()
            .ok_or_else(|| PoolError::InstanceError(idx, "enroll 响应缺少 peer".into()))?;
        // Cloudflare returns `host:port` with port 0 for the MASQUE endpoints;
        // usque.json stores a bare host (the port is always 443).
        let endpoint_v4 = {
            let raw = if peer.endpoint.v4.is_empty() {
                peer.endpoint.v6.clone()
            } else {
                peer.endpoint.v4.clone()
            };
            raw.rsplit_once(':')
                .filter(|(_, p)| p.parse::<u16>().map(|n| n == 0).unwrap_or(false))
                .map(|(h, _)| h.to_string())
                .unwrap_or(raw)
        };
        // Normalize the endpoint to a node whose certificate our TLS config
        // actually accepts. Registration sometimes hands out 162.159.192.x,
        // which presents a chain we fail with `invalid peer certificate:
        // UnknownIssuer` — deterministically, on every retry, so the instance
        // can never come up (seen 2026-11-18 on warp-82/148/149; 11 more
        // landmines were patched on disk). The account identity is portable
        // across WARP edges, so any healthy node works, exactly like the
        // pinned pub key below.
        const CF_ENDPOINT_V4: &str = "162.159.198.2";
        let endpoint_v4 = if endpoint_v4.starts_with("162.159.192.") {
            tracing::warn!(idx, from = %endpoint_v4, "注册返回 192.x 节点（证书不受信），已替换");
            CF_ENDPOINT_V4.to_string()
        } else {
            endpoint_v4
        };
        // The response carries the key as base64 SPKI; usque.json wants PEM.
        // The endpoint's pinned key is Cloudflare's *server* certificate, which
        // is the same for every account. `PATCH /reg/<id>` returns it in a
        // shape that does not round-trip through `asn1` (it comes back as a
        // bare point), and usque rejects that with a structure error. Using the
        // known-good document is both simpler and correct — every account in
        // `usque register` output carries exactly this value.
        const CF_ENDPOINT_PUB_KEY: &str = "-----BEGIN PUBLIC KEY-----\n\
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEIaU7MToJm9NKp8YfGxR6r+/h4mcG\n\
7SxI8tsW8OR1A5tv/zCzVbCRRh2t87/kxnP6lAy0lkr7qYwu+ox+k3dr6w==\n\
-----END PUBLIC KEY-----\n";
        let endpoint_pub_key = CF_ENDPOINT_PUB_KEY.to_string();
        let _ = &peer.public_key;

        let ucfg = wg_store::UsqueConfig {
            private_key: private_b64,
            endpoint_v4: endpoint_v4.clone(),
            endpoint_v6: String::new(),
            endpoint_h2_v4: endpoint_v4,
            endpoint_h2_v6: String::new(),
            endpoint_pub_key,
            id: enrolled.id,
            access_token: enrolled.token,
            ipv4: v4,
            ipv6: v6,
        };
        ucfg.save(&wg_store::paths::usque_conf_path(&wg_store::dir(&self.base, idx)))?;
        Ok(ucfg)
    }

    /// Build the tunnel and listeners for an account.
    ///
    /// Public so the memory benchmark (and any caller that already has an
    /// account) can construct an instance without going through registration.
    pub async fn start_with_config(
        &self,
        idx: i64,
        ucfg: wg_store::UsqueConfig,
        verify_ip: bool,
    ) -> Result<Arc<Instance>> {
        let dir = wg_store::dir(&self.base, idx);
        std::fs::create_dir_all(&dir).map_err(|e| PoolError::InstanceError(idx, e.to_string()))?;

        let opts = wg_tunnel::Options {
            keepalive: Duration::from_secs(self.cfg.tunnel_keepalive_seconds.max(0) as u64),
            connect_port: self.cfg.connect_port,
            use_ipv6_endpoint: false,
            dns_servers: self
                .cfg
                .dns_servers
                .iter()
                .filter_map(|s| s.parse().ok())
                .collect(),
            dns_timeout: Duration::from_secs(2),
        };
        let tunnel = Tunnel::new(ucfg.clone(), opts);

        // The dial is installed by the engine layer; without it the tunnel
        // stays in `starting` and the instance is not schedulable.
        let mut meta = Meta::read(&dir)?.unwrap_or_default();

        // A directory written by the Node version carries no `index`/`name`/
        // `status` and uses camelCase (`createdAt`/`ip`). Derive the missing
        // pieces from the index so such an instance is fully schedulable
        // rather than silently half-initialised.
        if meta.index == 0 {
            meta.index = idx;
        }
        if meta.name.is_empty() {
            meta.name = wg_store::name(idx);
        }
        if meta.transport.is_empty() {
            meta.transport = self.cfg.warp_transport.clone();
        }
        // A status written by a previous run (Node or an earlier us) is stale:
        // whatever it said, the tunnel is being rebuilt right now. Only `stopped`
        // is meaningful to preserve, and only when this is a plain warm start
        // with no data plane attached.
        if meta.status.is_empty() || meta.status != status::STOPPED {
            meta.status = status::RUNNING.to_string();
        }
        if meta.created_at == 0 {
            meta.created_at = now_millis();
        }
        meta.ipv6 = ucfg.ipv6.clone();
        meta.engine = Some("embedded".into());
        meta.write(&dir)?;

        let _ = verify_ip;
        let inst = Arc::new(Instance {
            index: idx,
            dir,
            meta: RwLock::new(meta),
            tunnel,
            port: self.cfg.account_port(idx),
            whitelist_port: self.cfg.whitelist_port(idx),
            last_exit_ipv6: RwLock::new(String::new()),
            last_exit_ipv4: RwLock::new(String::new()),
            cf_403_count: std::sync::atomic::AtomicI64::new(0),
            cf_check_count: std::sync::atomic::AtomicI64::new(0),
            fail_streak: std::sync::atomic::AtomicU32::new(0),
            last_fail_at: std::sync::atomic::AtomicI64::new(0),
            last_restart_at: std::sync::atomic::AtomicI64::new(0),
            leak_streak: std::sync::atomic::AtomicU32::new(0),
            last_ok_at: std::sync::atomic::AtomicI64::new(0),
            conn_fail_count: std::sync::atomic::AtomicI64::new(0),
            cf_last_code: RwLock::new(0),
            // The outbound dial for this instance's SOCKS5 listeners.
            dial: RwLock::new(None),
            listeners: tokio::sync::Mutex::new(Vec::new()),
            listeners_ready: std::sync::atomic::AtomicBool::new(false),
        });
        self.instances.write().await.insert(idx, inst.clone());
        Ok(inst)
    }

    /// Start an instance's native MASQUE data plane and open its listeners.
    ///
    /// This is the production path: it dials Cloudflare over QUIC/HTTP-3 and
    /// hands the resulting connection to the SOCKS5 layer. Returns the number of
    /// listeners opened (0, 1 or 2).
    ///
    /// The QUIC connection is established once and shared; each proxied TCP
    /// connection opens its own request stream on it, so 200 instances cost 200
    /// QUIC connections rather than one per connection.
    pub async fn attach_masque(&self, idx: i64) -> Result<usize> {
        let inst = self
            .instances
            .read()
            .await
            .get(&idx)
            .cloned()
            .ok_or(PoolError::NotFound(idx))?;

        // HTTP/2 CONNECT-IP is the path this deployment can actually use: UDP
        // 443 to Cloudflare is blocked here, which is why the Node version runs
        // `usque --http2`. `WARP_NATIVE=quic` forces the QUIC dialer instead.
        let mode = std::env::var("WARP_NATIVE").unwrap_or_else(|_| "h2".to_string());
        if mode != "quic" {
            let ucfg = inst.tunnel.config().clone();
            // Resilient wrapper: Cloudflare resets CONNECT-IP streams when many
            // tunnels share one source IP, and the raw tunnel has no recovery
            // path. This one rebuilds on failure and keeps the same DialFn.
            let tunnel = wg_tunnel::connectip::ResilientTunnel::connect(
                &ucfg.endpoint_v4,
                &ucfg.endpoint_pub_key,
                &ucfg.private_key,
                &ucfg.ipv6,
                &ucfg.ipv4,
                true,
            )
            .await
            .map_err(|e| {
                PoolError::Tunnel(format!("warp-{} 原生 CONNECT-IP 失败: {}", idx, e))
            })?;
            let tunnel = std::sync::Arc::new(tunnel);
            let dial = tunnel.dial_fn();
            // `set_resilient` starts the idle-rebuild watcher and owns its
            // handle; spawning it here as well would leave a second, unstoppable
            // loop pinning the tunnel after every attach.
            inst.tunnel.set_resilient(tunnel);
            return self.attach_dial(idx, dial).await;
        }


        let dialer = wg_tunnel::masque::MasqueDialer::new(
            inst.tunnel.config().clone(),
            Duration::from_secs(self.cfg.tunnel_keepalive_seconds.max(0) as u64),
            self.cfg
                .dns_servers
                .iter()
                .filter_map(|s| s.parse().ok())
                .collect(),
            Duration::from_secs(2),
            self.cfg.connect_port,
        );

        // A failed QUIC handshake is not fatal to the pool: the instance stays
        // `running` and can be probed/rotated, exactly like the Go version.
        let conn = match dialer.connect().await {
            Ok(c) => c,
            Err(e) => {
                inst.set_status(wg_core::status::UNHEALTHY).await;
                return Err(PoolError::Tunnel(format!(
                    "warp-{} MASQUE 连接失败: {}",
                    idx, e
                )));
            }
        };

        let dialer = std::sync::Arc::new(dialer);
        let conn = std::sync::Arc::new(conn);
        let dial: wg_tunnel::DialFn = std::sync::Arc::new(move |target| {
            let dialer = dialer.clone();
            let conn = conn.clone();
            Box::pin(async move { dialer.dial(&conn, &target).await.map_err(std::io::Error::other) })
        });

        self.attach_dial(idx, dial).await
    }

    /// Attach an instance via the external `usque` engine — the data plane the
    /// Node version actually runs.
    ///
    /// This spawns `usque socks` per instance and dials through its local SOCKS5
    /// port. It is the fallback for networks where UDP 443 to Cloudflare is
    /// blocked: the `--http2` flag routes the tunnel over TCP 443 instead.
    ///
    /// Costs one extra process per instance, so it gives up most of the memory
    /// win — but it is the only path that works on those networks today.
    pub async fn attach_engine(&self, idx: i64, binary: &str, http2: bool) -> Result<usize> {
        let inst = self
            .instances
            .read()
            .await
            .get(&idx)
            .cloned()
            .ok_or(PoolError::NotFound(idx))?;

        // `20000` is not arbitrary: it is the Node version's `ENGINE_PORT_BASE`,
        // and chatgpt2api-go holds per-account proxy bindings of the form
        // `127.0.0.1:20000+<index>`. Reusing the same base means those bindings
        // keep resolving to a live engine without touching the consumer.
        const ENGINE_PORT_BASE: i64 = 20000;
        let engine_port = (ENGINE_PORT_BASE + idx) as u16;
        let engine = wg_tunnel::ExternalEngine::new(binary);
        let pid = engine
            .start(&wg_store::paths::usque_conf_path(&inst.dir), engine_port, http2)
            .await
            .map_err(|e| PoolError::Tunnel(e.to_string()))?;

        // Give the child a moment to bind its SOCKS5 port. usque binds the port
        // before the MASQUE handshake, so a short wait is enough — but the first
        // spawn on a cold box can take a few seconds.
        let mut bound = false;
        for _ in 0..80 {
            if tokio::net::TcpStream::connect(format!("127.0.0.1:{}", engine_port))
                .await
                .is_ok()
            {
                bound = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if !bound {
            inst.set_status(wg_core::status::UNHEALTHY).await;
            return Err(PoolError::Tunnel(format!(
                "warp-{} 引擎端口 {} 未就绪（pid {}）",
                idx, engine_port, pid
            )));
        }

        let port = engine_port;
        let dial: wg_tunnel::DialFn = std::sync::Arc::new(move |target| {
            let port = port;
            Box::pin(async move {
                // The engine's SOCKS5 is unauthenticated and loopback-only, so
                // hand it the hostname and let it resolve inside the tunnel.
                let mut s = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port)).await?;
                s.set_nodelay(true).ok();
                let mut out = Vec::with_capacity(32);
                out.extend_from_slice(&[0x05, 0x01, 0x00]);
                s.write_all(&out).await?;
                let mut rep = [0u8; 2];
                s.read_exact(&mut rep).await?;
                if rep[1] != 0x00 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "engine socks auth refused",
                    ));
                }
                // CONNECT to the target, ATYP = domain.
                let mut req = vec![0x05, 0x01, 0x00, 0x03];
                let host = target.rsplit_once(':').map(|(h, _)| h).unwrap_or(&target);
                let port = target
                    .rsplit_once(':')
                    .and_then(|(_, p)| p.parse::<u16>().ok())
                    .unwrap_or(443);
                req.push(host.len() as u8);
                req.extend_from_slice(host.as_bytes());
                req.extend_from_slice(&port.to_be_bytes());
                s.write_all(&req).await?;
                let mut head = [0u8; 4];
                s.read_exact(&mut head).await?;
                if head[1] != 0x00 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        format!("engine connect failed: {}", head[1]),
                    ));
                }
                // Skip the bound address.
                match head[3] {
                    0x01 => {
                        let mut a = [0u8; 6];
                        s.read_exact(&mut a).await?;
                    }
                    0x03 => {
                        let mut l = [0u8; 1];
                        s.read_exact(&mut l).await?;
                        let mut a = vec![0u8; l[0] as usize + 2];
                        s.read_exact(&mut a).await?;
                    }
                    0x04 => {
                        let mut a = [0u8; 18];
                        s.read_exact(&mut a).await?;
                    }
                    _ => {}
                }
                Ok(Box::new(s) as wg_tunnel::AnyStream)
            })
        });

        let opened = self.attach_dial(idx, dial.clone()).await?;

        // Detect the real exit addresses. This is what the console's "IPv6/IPv4
        // 出口" columns show, and the assigned address is *not* the exit — the
        // tunnel decides what Cloudflare routes from.
        //
        // Both families are probed, like the Node version's `checkExitIP`:
        // IPv6 is the per-account identity, IPv4 verifies connectivity through
        // Cloudflare's shared NAT. A failed probe leaves the column blank
        // rather than failing the instance.
        if opened > 0 {
            // A dedicated timeout, not `ip_check_interval`: that key is also
            // used to pace exit-IP detection, and the live deployment has it at
            // 60000 ms — which made every attach, and therefore every restart,
            // block for two minutes per family when the exit was unreachable.
            let secs = self.cfg.health_probe_timeout_seconds.clamp(3, 30) as u64;
            let timeout = Duration::from_secs(secs);

            let v6 = {
                let url = self.cfg.ip_check_url_v6.trim();
                if url.is_empty() {
                    String::new()
                } else {
                    wg_tunnel::probe_exit(&dial, url, timeout).await.0
                }
            };
            let v4 = {
                let url = self.cfg.ip_check_url.trim();
                if url.is_empty() {
                    String::new()
                } else {
                    wg_tunnel::probe_exit(&dial, url, timeout).await.1
                }
            };

            if !v6.is_empty() || !v4.is_empty() {
                if let Some(inst) = self.instances.read().await.get(&idx) {
                    if !v6.is_empty() {
                        *inst.last_exit_ipv6.write().await = v6;
                    }
                    if !v4.is_empty() {
                        *inst.last_exit_ipv4.write().await = v4;
                    }
                }
            }
        }

        Ok(opened)
    }

    /// Install the outbound dial for an instance and open its SOCKS5 listeners.
    ///
    /// The credential-mode port is always opened. The whitelist port is opened
    /// only when `ip_whitelist` is non-empty — an empty list means "not in
    /// whitelist mode", exactly like the Node version's sing-box config.
    ///
    /// Returns the number of listeners opened (0, 1 or 2).
    pub async fn attach_dial(
        &self,
        idx: i64,
        dial: wg_tunnel::DialFn,
    ) -> Result<usize> {
        let inst = self
            .instances
            .read()
            .await
            .get(&idx)
            .cloned()
            .ok_or(PoolError::NotFound(idx))?;

        {
            let mut slot = inst.dial.write().await;
            *slot = Some(dial.clone());
        }
        // The tunnel dials through the same function, so a single install
        // covers both the API-side probe and the SOCKS5 outbound.
        inst.tunnel.start(dial)?;

        self.ensure_instance_listeners(&inst).await
    }

    /// Repair any missing or exited SOCKS listener without disturbing the
    /// healthy tunnel. Called by both attach and the health sweep.
    async fn ensure_instance_listeners(&self, inst: &Arc<Instance>) -> Result<usize> {
        let mut listeners = inst.listeners.lock().await;
        listeners.retain_mut(|listener| !listener.task.is_finished());
        let whitelist_on = self.whitelist_enabled().await;
        let has_credential = listeners.iter().any(|l| l.port == inst.port);
        let has_whitelist = listeners.iter().any(|l| l.port == inst.whitelist_port);
        if has_credential && has_whitelist == whitelist_on {
            // Steady-state probes only take this per-instance lock and read
            // the task atomics. No global pool lock, whitelist clone, bind or
            // status write is needed while every expected listener is alive.
            inst.listeners_ready
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(0);
        }
        // Only the slow repair path needs to confirm that this Arc is still
        // the instance registered in the pool. A healthy fast path changes no
        // sockets; if stop/delete raced it, close_listeners still owns the
        // same lock and clears both the tasks and listeners_ready afterwards.
        let is_current = self
            .instances
            .read()
            .await
            .get(&inst.index)
            .is_some_and(|current| Arc::ptr_eq(current, inst));
        if !is_current {
            return Err(PoolError::NotFound(inst.index));
        }
        let mut opened = 0;
        let mut failed = Vec::new();
        if !has_credential {
            match self.open_listener(inst, inst.port, false, &mut listeners).await {
                Ok(()) => opened += 1,
                Err(e) => failed.push((inst.port, e)),
            }
        }

        if whitelist_on {
            if !has_whitelist {
                match self
                    .open_listener(inst, inst.whitelist_port, true, &mut listeners)
                    .await
                {
                    Ok(()) => opened += 1,
                    Err(e) => failed.push((inst.whitelist_port, e)),
                }
            }
        } else {
            Self::close_listener_port(&mut listeners, inst.whitelist_port).await;
        }
        drop(listeners);

        if !failed.is_empty() {
            inst.listeners_ready
                .store(false, std::sync::atomic::Ordering::Relaxed);
            inst.set_status(status::UNHEALTHY).await;
            for (port, error) in failed {
                tracing::warn!(index = inst.index, port, error = %error, "SOCKS 监听器自动修复失败");
            }
            return Err(PoolError::InstanceError(
                inst.index,
                "SOCKS 监听器未能全部恢复".into(),
            ));
        }
        inst.listeners_ready
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(opened)
    }

    async fn close_listener_port(listeners: &mut Vec<ListenerTask>, port: i64) {
        let mut i = 0;
        while i < listeners.len() {
            if listeners[i].port != port {
                i += 1;
                continue;
            }
            let stale = listeners.remove(i);
            stale.task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(2), stale.task).await;
        }
    }

    async fn open_listener(
        &self,
        inst: &Arc<Instance>,
        port: i64,
        whitelist: bool,
        listeners: &mut Vec<ListenerTask>,
    ) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?;
        let server = Arc::new(wg_socks::Server {
            listener,
            require_auth: !whitelist && self.cfg.proxy_auth_enabled,
            username: if whitelist { String::new() } else { self.cfg.proxy_username.clone() },
            password: if whitelist { String::new() } else { self.cfg.proxy_password.clone() },
            whitelist: if whitelist {
                self.whitelist_nets()
            } else {
                Arc::new(std::sync::RwLock::new(Vec::new()))
            },
            dial: Self::live_dial(inst),
            dial_timeout: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(self.cfg.socks_tcp_timeout_seconds.max(0) as u64),
            resolve: None,
        });
        let handle = tokio::spawn(async move {
            if let Err(e) = wg_socks::serve(server).await {
                tracing::warn!(port, error = %e, "SOCKS 监听任务退出");
            }
        });
        listeners.push(ListenerTask { port, task: handle });
        Ok(())
    }

    /// Build a SOCKS dial that looks up the instance's current tunnel dial.
    ///
    /// The listener outlives the tunnel it was created for: `restart_engine`
    /// swaps `inst.dial` to a freshly built tunnel while the port stays bound.
    /// Capturing a `DialFn` at bind time would pin every later connection to
    /// the old (dead) tunnel — that is the "port listens but nothing forwards"
    /// symptom that made a rebuild look like a no-op.
    fn live_dial(inst: &Arc<Instance>) -> wg_socks::DialFn {
        let weak = Arc::downgrade(inst);
        Arc::new(move |_ctx, target| {
            let weak = weak.clone();
            Box::pin(async move {
                let Some(inst) = weak.upgrade() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "实例已移除",
                    ));
                };
                let Some(dial) = inst.dial_now() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "隧道未启动",
                    ));
                };
                dial(target).await
            })
        })
    }

    /// Abort an instance's SOCKS listeners, which releases its ports.
    async fn close_listeners(inst: &Instance) {
        let mut handles = inst.listeners.lock().await;
        let drained: Vec<_> = handles.drain(..).collect();
        inst.listeners_ready
            .store(false, std::sync::atomic::Ordering::Relaxed);
        for listener in &drained {
            listener.task.abort();
        }
        // Same reason as `close_whitelist_listener`: abort is asynchronous, and
        // the caller is about to bind these ports again (stop/start, delete).
        for listener in drained {
            let _ = tokio::time::timeout(Duration::from_secs(2), listener.task).await;
        }
    }

    /// Stop an instance: close the tunnel and listeners, keep the account.
    pub async fn stop_instance(&self, idx: i64) -> Result<()> {
        let inst = self
            .instances
            .write()
            .await
            .remove(&idx)
            .ok_or(PoolError::NotFound(idx))?;
        inst.tunnel.stop();
        // Dropping the `Instance` is not enough: the listener tasks hold their
        // own `Arc<wg_socks::Server>` and keep the port bound forever, so a
        // "stopped" instance still accepted TCP and then failed every CONNECT.
        Self::close_listeners(&inst).await;
        Self::kill_engine(&inst.dir).await;
        let dir = inst.dir.clone();
        let mut meta = inst.meta().await;
        meta.status = status::STOPPED.to_string();
        meta.write(&dir)?;
        Ok(())
    }

    /// Bring the running count in line with `resident_count`.
    ///
    /// Stopping from the highest index keeps the low, long-lived instances (and
    /// their IPs) stable, which is what the console shows first. Directories are
    /// kept on disk: shrinking is a pause, not a delete, so growing again reuses
    /// the same accounts instead of registering new ones.
    ///
    /// Returns how many instances were stopped or started.
    pub async fn reconcile_resident(&self) -> Result<usize> {
        // Instances the operator stopped on purpose are not missing capacity.
        // Counting them out of the target is what stops the 60 s loop from
        // warm-starting them again (which is how `/api/stop` "came back" on its
        // own within 11 minutes, with no probe and no log line).
        let paused = self.paused_indexes().await;
        let target = (self.resident().max(0) - paused.len() as i64).max(0);
        if !paused.is_empty() {
            tracing::debug!(paused = paused.len(), target, "目标数已扣除人工停止的实例");
        }
        let mut running: Vec<i64> = {
            let map = self.instances.read().await;
            map.keys().copied().collect()
        };
        running.sort_unstable();

        let mut changed = 0usize;

        // Shrink: stop the tail.
        if running.len() as i64 > target {
            let excess = running.len() as i64 - target;
            for idx in running.iter().rev().take(excess as usize) {
                if let Err(e) = self.stop_instance(*idx).await {
                    tracing::warn!(index = idx, error = %e, "缩容停止实例失败");
                } else {
                    changed += 1;
                }
            }
            tracing::info!(stopped = changed, target, "缩容完成");
            return Ok(changed);
        }

        // Grow: warm-start existing directories first (no re-registration),
        // then create fresh accounts if the disk has nothing left to reuse.
        let mut idle_dirs: Vec<i64> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.base) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let Some(rest) = name.strip_prefix("warp-") else {
                    continue;
                };
                let Ok(i) = rest.parse::<i64>() else { continue };
                if !running.contains(&i) {
                    idle_dirs.push(i);
                }
            }
        }
        idle_dirs.sort_unstable();

        // Even with the target adjusted, never warm-start a paused directory:
        // the operator may have stopped it *after* raising `resident_count`.
        idle_dirs.retain(|i| !paused.contains(i));

        for idx in idle_dirs {
            if self.instances.read().await.len() as i64 >= target {
                break;
            }
            // `start_existing` only rebuilds the bookkeeping (a fresh
            // `Instance` with no dial and no listeners). The data plane has to
            // be attached on top, exactly like `start_instance` does — without
            // it the instance is registered as `running`, its port is never
            // bound, and every request to it fails while the console shows a
            // healthy pool. Measured: scaling 30 -> 40 reported `changed: 10`,
            // ports 10040-10049 never listened, yet stats said 40/40 healthy.
            match self.start_existing(idx).await {
                Ok(()) => {
                    self.attach_data_plane(idx).await;
                    changed += 1;
                }
                Err(e) => tracing::warn!(index = idx, error = %e, "扩容暖启动失败"),
            }
        }

        while (self.instances.read().await.len() as i64) < target {
            let idx = self.next_free_index().await;
            // `create` registers the account and builds the instance, but it
            // also stops short of the data plane.
            if self.create(idx).await.is_err() {
                break;
            }
            self.attach_data_plane(idx).await;
            changed += 1;
        }

        Ok(changed)
    }

    /// Probe one instance and act on the result.
    ///
    /// This used to write the exit address on success and do nothing at all on
    /// failure. A tunnel whose engine had died therefore kept
    /// `status == running` forever: the console reported 998 healthy instances
    /// while only 32 distinct exit addresses actually existed, and clients got
    /// SOCKS5 CONNECT requests that never received an ack.
    ///
    /// A failed probe now bumps the streak and demotes the instance, which is
    /// what the scheduler and the repair loop look at.
    ///
    /// Returns true when the instance answered.
    async fn probe_one(&self, idx: i64) -> bool {
        let Some(inst) = self.get(idx).await else {
            return false;
        };

        // An instance the operator stopped must stay stopped. `stop_instance`
        // takes it out of the map, so this only covers the window where a pause
        // races a sweep — but reviving from here would look exactly like the
        // reconcile-loop bug this guard documents.
        if inst.meta.read().await.paused {
            return true;
        }

        // No dial means no tunnel at all: that is a failure, not a no-op.
        let Some(dial) = inst.dial_now() else {
            self.mark_probe_failed(&inst).await;
            return false;
        };

        // A tunnel that is being rebuilt right now is neither healthy nor dead.
        // At 184 instances a reset lands every few seconds somewhere in
        // the pool, so the sweep always catches a few instances mid-rebuild;
        // counting those as failures made `unhealthy` oscillate 3-4 on a pool
        // where every port answered (2026-11-19). The rebuild finishes in
        // ~200 ms normally; the next sweep will see the live tunnel.
        //
        // The exemption is time-boxed: a rebuild that never finishes is a dead
        // tunnel, and exempting it forever is how instances stayed in rotation
        // with every request through them hanging.
        if inst
            .tunnel
            .resilient()
            .is_some_and(|t| t.is_reconnecting() && t.reconnecting_for() < REBUILD_EXEMPT)
        {
            return true;
        }

        // The tunnel probe does not traverse the public SOCKS listener. Repair
        // the listener first so a healthy tunnel cannot mask a dead proxy port.
        if self.ensure_instance_listeners(&inst).await.is_err() {
            self.mark_probe_failed(&inst).await;
            return false;
        }

        if !inst
            .listeners_ready
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.mark_probe_failed(&inst).await;
            return false;
        }

        let timeout =
            Duration::from_secs(self.cfg.health_probe_timeout_seconds.clamp(3, 30) as u64);
        let v6_url = self.cfg.ip_check_url_v6.trim().to_string();
        let v4_url = self.cfg.ip_check_url.trim().to_string();

        // Both probe URLs disabled: there is nothing to check against, so treat
        // the tunnel as up if a dial can be installed. Returning a failure here
        // would mean "turning off the IP probe turns off health checking",
        // which showed up as a pool reporting `available: 0, unhealthy: 10`
        // while 9 of its 10 ports were serving requests fine.
        if v6_url.is_empty() && v4_url.is_empty() {
            Self::note_probe_ok(&inst);
            {
                let mut m = inst.meta.write().await;
                if m.status != status::RUNNING {
                    m.status = status::RUNNING.to_string();
                }
            }
            inst.listeners_ready
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return true;
        }

        // Both families at once. Sequentially, a dead tunnel costs two full
        // timeouts per probe, which is what made a 1000-instance sweep unable to
        // finish inside its own interval.
        let probe_v6 = async {
            if v6_url.is_empty() {
                String::new()
            } else {
                wg_tunnel::probe_exit(&dial, &v6_url, timeout).await.0
            }
        };
        let probe_v4 = async {
            if v4_url.is_empty() {
                String::new()
            } else {
                wg_tunnel::probe_exit(&dial, &v4_url, timeout).await.1
            }
        };
        let (v6, v4) = tokio::join!(probe_v6, probe_v4);

        if v6.is_empty() && v4.is_empty() {
            // Second opinion before calling it dead. "The tunnel is dead" and
            // "this exit cannot reach the IP-echo endpoint" look identical to
            // the probes above; an endpoint that only has to answer `204`
            // separates them, and this is what keeps the sweep from demoting
            // working instances over a blocked echo service.
            if self.confirm_alive(&dial, timeout).await {
                Self::note_probe_ok(&inst);
                {
                    let mut m = inst.meta.write().await;
                    if m.status != status::RUNNING {
                        m.status = status::RUNNING.to_string();
                    }
                }
                inst.listeners_ready
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return true;
            }
            self.mark_probe_failed(&inst).await;
            return false;
        }

        if !v6.is_empty() {
            *inst.last_exit_ipv6.write().await = v6;
        }
        if !v4.is_empty() {
            *inst.last_exit_ipv4.write().await = v4;
        }

        Self::note_probe_ok(&inst);
        {
            let mut m = inst.meta.write().await;
            if m.status != status::RUNNING {
                m.status = status::RUNNING.to_string();
            }
        }
        inst.listeners_ready
            .store(true, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Ask the confirm endpoint whether the tunnel still moves bytes.
    ///
    /// Any HTTP answer counts: a 404 from a captive-portal endpoint still proves
    /// the exit carried a request and brought a response back. No answer at all
    /// (timeout, refused, reset) is the only failure.
    async fn confirm_alive(&self, dial: &wg_tunnel::DialFn, timeout: Duration) -> bool {
        let url = self.cfg.health_probe_confirm_url.trim();
        if url.is_empty() {
            return false;
        }
        self.probe_stats
            .confirms
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        wg_tunnel::probe_status(dial, url, timeout).await.is_some()
    }

    /// Find the `usque socks` process serving one instance.
    ///
    /// Matched by the `usque.json` path in its command line: the pool spawns one
    /// engine per instance directory and passes that path, so it is a unique
    /// key. `Tunnel` does not expose the child's pid.
    fn find_engine_pid(dir: &std::path::Path) -> Option<u32> {
        let needle = dir.join("usque.json");
        let needle = needle.to_str()?;
        for e in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = e
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            let cmd = String::from_utf8_lossy(&cmdline).replace('\0', " ");
            if cmd.contains(needle) && cmd.contains("usque") {
                return Some(pid);
            }
        }
        None
    }

    /// Count an engine's established connections to Cloudflare.
    ///
    /// Reads `/proc/net/tcp` rather than shelling out to `ss`: this runs once
    /// per instance per sweep and a process spawn each time would cost more
    /// than the check itself.
    ///
    /// Returns `None` when the engine pid is unknown or the file is unreadable,
    /// which callers treat as "nothing to do".
    fn engine_conn_count(pid: u32) -> Option<usize> {
        // The engine listens locally and dials out to Cloudflare. Only count
        // sockets owned by this pid, in ESTABLISHED (01) state.
        let mut inodes = std::collections::HashSet::new();
        let fd_dir = format!("/proc/{pid}/fd");
        for e in std::fs::read_dir(&fd_dir).ok()?.flatten() {
            if let Ok(link) = std::fs::read_link(e.path()) {
                if let Some(s) = link.to_str() {
                    if let Some(rest) = s.strip_prefix("socket:[") {
                        if let Some(num) = rest.strip_suffix(']') {
                            inodes.insert(num.to_string());
                        }
                    }
                }
            }
        }
        if inodes.is_empty() {
            return Some(0);
        }

        let mut n = 0usize;
        for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let mut it = line.split_whitespace();
                let _sl = it.next();
                let _local = it.next();
                let _remote = it.next();
                let Some(state) = it.next() else { continue };
                // inode is the 10th field; walk the rest.
                let inode = it.nth(5);
                if state != "01" {
                    continue;
                }
                if let Some(i) = inode {
                    if inodes.contains(i) {
                        n += 1;
                    }
                }
            }
        }
        Some(n)
    }

    /// Restart an engine whose connection count has run away.
    ///
    /// `usque --always-reconnect` opens a new TCP connection each time it dials
    /// an edge node and does not close the previous one. With 99 engines that
    /// reached 3,393 sockets (34 per engine) in a few hours; the same ratio was
    /// seen at 507 engines with 13,692. Left alone it exhausts Cloudflare's
    /// per-IP allowance and every tunnel stops working at once.
    ///
    /// The threshold is deliberately well above normal usage (a healthy engine
    /// sits at 1-5) so an instance is not recycled for routine churn.
    async fn recycle_if_leaky(&self, idx: i64) {
        let Some(inst) = self.get(idx).await else { return };

        // What counts as a leak depends on the data plane. The `usque` child
        // process leaks one Cloudflare socket per redial; the embedded
        // CONNECT-IP path has no child at all, so the same watchdog used to be
        // a silent no-op in production (`WARP_NATIVE=h2`). There the analogue is
        // the userspace stack's socket set: one socket per client connection,
        // which must return to zero when the client goes away.
        //
        // Two consecutive rounds above the limit are required, because one round
        // can simply be a burst of real concurrent traffic.
        let (limit, count, what) = match Self::find_engine_pid(&inst.dir) {
            Some(pid) => (
                self.cfg.health_max_conns.max(0) as usize,
                Self::engine_conn_count(pid),
                "引擎连接数",
            ),
            None => (
                self.cfg.health_max_sockets.max(0) as usize,
                inst.tunnel.resilient().and_then(|t| t.open_sockets()),
                "隧道 socket 数",
            ),
        };
        if limit == 0 {
            return;
        }
        let Some(n) = count else { return };
        if n < limit {
            inst.leak_streak
                .store(0, std::sync::atomic::Ordering::Relaxed);
            return;
        }

        let streak = inst
            .leak_streak
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        tracing::warn!(index = idx, conns = n, limit, streak, what, "连接数异常");
        if streak < 2 {
            return;
        }
        inst.leak_streak
            .store(0, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = self.restart_engine(idx).await {
            tracing::warn!(index = idx, error = %e, "清理重启失败");
        }
    }

    /// Record a failed probe: bump the streak and demote the instance.
    ///
    /// Two consecutive misses are required before demoting, so one slow probe
    /// against a temporarily busy endpoint does not take the instance out of
    /// rotation. Two guards keep that rule honest now that probes run
    /// concurrently and on demand:
    ///
    /// * a restarted instance gets `health_restart_grace_seconds` of quiet —
    ///   its tunnel is still handshaking, and counting that restarted the same
    ///   instance round after round;
    /// * two failures closer together than `health_fail_min_gap_seconds` are
    ///   one observation, so `start`/`rebuild`'s on-demand probe cannot supply
    ///   the second half of a "consecutive" pair.
    async fn mark_probe_failed(&self, inst: &Arc<Instance>) {
        use std::sync::atomic::Ordering::Relaxed;

        let now = now_millis();
        let grace = self.cfg.health_restart_grace_seconds.max(0) * 1000;
        let restarted = inst.last_restart_at.load(Relaxed);
        if restarted != 0 && now.saturating_sub(restarted) < grace {
            tracing::debug!(index = inst.index, "重启宽限期内，不计失败");
            return;
        }

        let gap = self.cfg.health_fail_min_gap_seconds.max(0) * 1000;
        let last = inst.last_fail_at.load(Relaxed);
        if last != 0 && now.saturating_sub(last) < gap {
            tracing::debug!(index = inst.index, "同一轮内的重复失败，不叠加");
            return;
        }

        inst.last_fail_at.store(now, Relaxed);
        let n = inst.fail_streak.fetch_add(1, Relaxed) + 1;
        if n >= 2 {
            let mut m = inst.meta.write().await;
            m.status = status::UNHEALTHY.to_string();
        }
    }

    /// A probe just succeeded: clear the failure bookkeeping and stamp the time.
    fn note_probe_ok(inst: &Instance) {
        use std::sync::atomic::Ordering::Relaxed;
        inst.fail_streak.store(0, Relaxed);
        inst.conn_fail_count.store(0, Relaxed);
        inst.last_ok_at.store(now_millis(), Relaxed);
    }

    /// Stop an instance *and* record that a human asked for it.
    ///
    /// The difference from `stop_instance` matters: the reconcile loop treats a
    /// missing instance as capacity to be refilled, so a bare stop came back on
    /// its own (measured: under 11 minutes, with nothing in the log, because a
    /// warm start never probes).
    pub async fn pause_instance(&self, idx: i64) -> Result<()> {
        self.stop_instance(idx).await?;
        let dir = wg_store::dir(&self.base, idx);
        let mut meta = wg_store::Meta::read(&dir)?.unwrap_or_default();
        meta.index = idx;
        meta.name = wg_store::name(idx);
        meta.status = status::STOPPED.to_string();
        meta.paused = true;
        meta.write(&dir)?;
        self.paused.write().await.insert(idx);
        tracing::info!(index = idx, "实例已被人工停止（巡检与扩容都不会拉起）");
        Ok(())
    }

    /// Start an instance the operator paused, clearing the pause flag first.
    pub async fn resume_instance(&self, idx: i64) -> Result<()> {
        let dir = wg_store::dir(&self.base, idx);
        if let Some(mut meta) = wg_store::Meta::read(&dir)? {
            if meta.paused {
                meta.paused = false;
                meta.write(&dir)?;
            }
        }
        self.paused.write().await.remove(&idx);
        self.start_instance(idx).await
    }

    /// Number of instances the operator stopped on purpose.
    pub async fn paused_count(&self) -> usize {
        self.paused_indexes().await.len()
    }

    /// Indexes the operator paused, read from `meta.json` on disk.
    ///
    /// Read from disk rather than kept in memory: the flag has to survive a
    /// restart, and the pool already treats `meta.json` as the source of truth.
    async fn paused_indexes(&self) -> Vec<i64> {
        // In-memory set, not a fresh scan: `/api/stats` polls this and the
        // console hits it every few seconds — 1000 `meta.json` reads per poll
        // would be absurd. The set is filled at construction and kept in sync
        // by `pause_instance` / `resume_instance`.
        let mut out: Vec<i64> = self.paused.read().await.iter().copied().collect();
        out.sort_unstable();
        out
    }

    /// Start a stopped instance (warm path).
    ///
    /// Probes right after start: otherwise a restarted instance keeps its
    /// stale (often empty) exit address and looks unhealthy forever, which
    /// made `start` appear to do nothing.
    ///
    /// `start_existing` only rebuilds the `Instance` bookkeeping; it installs
    /// no data plane, so the port would be bound with no tunnel behind it and
    /// every request would fail. Attach the engine too, exactly like boot.
    pub async fn start_instance(&self, idx: i64) -> Result<()> {
        self.start_existing(idx).await?;
        self.attach_data_plane(idx).await;
        self.probe_one(idx).await;
        Ok(())
    }

    /// Delete an instance: stop it and remove the directory.
    pub async fn delete_instance(&self, idx: i64) -> Result<()> {
        if let Some(inst) = self.instances.write().await.remove(&idx) {
            inst.tunnel.stop();
            Self::close_listeners(&inst).await;
            Self::kill_engine(&inst.dir).await;
        }
        wg_store::remove(&wg_store::dir(&self.base, idx))?;
        Ok(())
    }

    /// Rebuild: re-register the account at the same index.
    ///
    /// The old account is only discarded once the new one exists. Deleting
    /// first meant a failed registration (no network, registration API down)
    /// left the pool permanently short one instance — the caller saw an error
    /// *and* lost capacity, which is the worst of both.
    pub async fn rebuild(&self, idx: i64) -> Result<()> {
        // Register into a scratch directory first, so a failure is a no-op.
        let tmp = self.base.join(format!(".rebuild-{}-{}", idx, now_millis()));
        std::fs::create_dir_all(&tmp)
            .map_err(|e| PoolError::InstanceError(idx, e.to_string()))?;

        // Register first; the old account stays untouched if this fails.
        let ucfg = match self.register_account(idx).await {
            Ok(u) => u,
            Err(e) => {
                let _ = wg_store::remove(&tmp);
                return Err(e);
            }
        };
        let _ = wg_store::remove(&tmp);

        // New account in hand: stop the old tunnel and swap the config in.
        if let Some(inst) = self.instances.write().await.remove(&idx) {
            inst.tunnel.stop();
        }
        let dir = wg_store::dir(&self.base, idx);
        std::fs::create_dir_all(&dir)
            .map_err(|e| PoolError::InstanceError(idx, e.to_string()))?;
        ucfg.save(&wg_store::paths::usque_conf_path(&dir))?;
        // Same reasoning as `create`: `start_with_config` alone books the
        // instance without a data plane, leaving its port closed while the
        // console reports it running.
        self.start_with_config(idx, ucfg, false).await?;
        self.attach_data_plane(idx).await;
        self.probe_one(idx).await;
        Ok(())
    }



    /// Rotate: a rebuild gets a new account, hence a new exit IPv6.
    ///
    /// This **destroys the account** — it deletes the instance directory and
    /// registers a new one. Callers that only want to un-wedge a tunnel should
    /// use [`restart_engine`] instead, which keeps the same exit IP.
    pub async fn rotate(&self, idx: i64) -> Result<()> {
        self.rebuild(idx).await
    }

    /// Restart the data plane for one instance, keeping its account.
    ///
    /// The Node version's `restartInstanceEngine`: stop the engine, start it
    /// again from the same `usque.json`. No re-registration, so the exit IP is
    /// unchanged — this is the recovery path for a wedged tunnel, and it must
    /// never delete anything.
    ///
    /// This has to do three things, and for a long time it did only the first:
    ///
    /// 1. `tunnel.stop()` — drop the dial so new requests fail fast.
    /// 2. **Kill the engine process.** `usque` ignores SIGTERM while it is
    ///    reconnecting and, being `kill_on_drop(false)`, outlives us. Without
    ///    this the old process keeps its Cloudflare sockets and its port, and
    ///    the replacement either loses the bind race or doubles the connection
    ///    count.
    /// 3. **Reattach the data plane.** The old `start_with_config` call built a
    ///    brand-new `Instance` with `dial: None` and a closed socket; every
    ///    "restart" therefore replaced a working port with an empty shell that
    ///    could never pass the next probe. Production logged 43,647 restarts
    ///    in nine days and recovered zero instances — the sweep was restarting
    ///    the same corpse forever.
    pub async fn restart_engine(&self, idx: i64) -> Result<()> {
        let inst = self
            .instances
            .read()
            .await
            .get(&idx)
            .cloned()
            .ok_or(PoolError::NotFound(idx))?;
        // Stamp before anything else: `attach_data_plane` probes the new
        // tunnel, and that probe must not be able to count as a failure.
        inst.last_restart_at
            .store(now_millis(), std::sync::atomic::Ordering::Relaxed);
        inst.tunnel.stop();

        // Step 2: kill the process that owns the sockets, and wait for the
        // kernel to release them before the replacement tries to bind.
        Self::kill_engine(&inst.dir).await;

        // Fail before spawning anything if the account is gone: the engine
        // would only log a confusing "no such file" otherwise.
        if wg_store::UsqueConfig::read(&inst.dir)?.is_none() {
            return Err(PoolError::InstanceError(idx, "缺少 usque.json".into()));
        }

        // Step 3: rebuild the data plane on the *same* `Instance`, so the
        // listeners and their ports survive.
        self.attach_data_plane(idx).await;

        // Step 4: verify. `attach_data_plane` installs a dial but does not
        // publish a status, and only a successful probe sets `running` again.
        // Without this call a recovered instance stayed `unhealthy` — and
        // therefore out of rotation — until the sweep happened to reach its
        // index again, which at 1000 instances is tens of minutes of lost
        // capacity for a tunnel that is already fine.
        if !self.probe_one(idx).await {
            tracing::warn!(index = idx, "重启后复验仍未恢复");
        }
        Ok(())
    }

    /// Attach whichever data plane this deployment is configured for.
    ///
    /// Mirrors the boot-time decision in `wg-bin`, so a runtime restart never
    /// contradicts how the process came up: `WARP_NATIVE=h2` means the native
    /// CONNECT-IP path, `quic` means the `usque` subprocess (the flag names the
    /// transport shape, and UDP 443 is blocked on these hosts, so it selects
    /// the engine), and unset falls back to the historical `masque_http2`.
    ///
    /// A failure is logged and the instance is demoted, not propagated: the
    /// caller asked to start the instance, and a running-but-unhealthy one is
    /// more useful than an error that leaves it half-started.
    pub async fn attach_data_plane(&self, idx: i64) {
        let mode = std::env::var("WARP_NATIVE").unwrap_or_default();
        let use_engine = match mode.as_str() {
            "h2" => false,
            "quic" => true,
            _ => self.cfg.masque_http2 || std::env::var("WARP_FORCE_ENGINE").is_ok(),
        };
        let res = if use_engine {
            self.attach_engine(idx, &self.engine_binary(), self.cfg.masque_http2)
                .await
                .map(|_| ())
        } else {
            self.attach_masque(idx).await.map(|_| ())
        };
        if let Err(e) = res {
            tracing::warn!("warp-{} 数据面启动失败: {}", idx, e);
            if let Some(inst) = self.get(idx).await {
                inst.set_status(wg_core::status::UNHEALTHY).await;
            }
        }
    }

    /// The `usque` binary this Manager starts engines from.
    fn engine_binary(&self) -> String {
        std::env::var("WARP_USQUE_BIN").unwrap_or_else(|_| "/usr/local/bin/usque".to_string())
    }

    /// SIGKILL the engine serving `dir` and wait for its sockets to go away.
    ///
    /// `usque` ignores SIGTERM while reconnecting, so SIGKILL is the only
    /// signal that reliably lands. Waiting matters: the port is only free after
    /// the process is reaped, and the caller is about to bind it again.
    async fn kill_engine(dir: &std::path::Path) {
        let Some(pid) = Self::find_engine_pid(dir) else {
            return;
        };
        #[cfg(unix)]
        {
            // SAFETY: `kill` with a pid we just read from /proc. A pid can be
            // recycled between the read and the signal, but the window here is
            // microseconds and the worst case is signalling an unrelated
            // process — the alternative (leaving the engine alive) is strictly
            // worse, since it keeps every Cloudflare socket open.
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe {
                kill(pid as i32, 9);
            }
        }
        // Give the kernel a moment to tear the sockets down. The engine holds
        // dozens of Cloudflare connections; releasing them is not instant.
        for _ in 0..40 {
            if !wg_tunnel::process_alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // ---------------------------------------------------------------- queries

    pub async fn get(&self, idx: i64) -> Option<Arc<Instance>> {
        self.instances.read().await.get(&idx).cloned()
    }

    pub async fn count(&self) -> usize {
        self.instances.read().await.len()
    }

    /// Instances that are running AND not unhealthy.
    pub async fn healthy_count(&self) -> usize {
        self.instances
            .read()
            .await
            .values()
            .filter(|i| i.is_healthy_now())
            .count()
    }

    pub async fn all(&self) -> Vec<Arc<Instance>> {
        let mut v: Vec<Arc<Instance>> = self.instances.read().await.values().cloned().collect();
        v.sort_by_key(|i| i.index);
        v
    }

    /// The public IP used in the `proxy` field of an acquire response.
    ///
    /// `auto-detect` means "whatever address a client should dial". A bare
    /// `127.0.0.1` is wrong when the caller is a sibling container: it would
    /// resolve to the container itself. Prefer the host's docker-bridge address
    /// (172.17.0.1) when it exists, then fall back to the primary interface.
    pub async fn public_ip(&self) -> String {
        if self.cfg.public_ip != "auto-detect" && !self.cfg.public_ip.is_empty() {
            return self.cfg.public_ip.clone();
        }
        detect_public_ip()
    }

    /// Apply a new whitelist, reopening the whitelist listeners.
    /// Apply a new whitelist: validate and persist it.
    ///
    /// This used to parse the entries and then throw them away, so
    /// `POST /api/whitelist` answered success while changing nothing. The
    /// whitelist ports kept enforcing the list captured when their listener was
    /// built, and a restart lost the edit entirely because only memory had been
    /// touched — a freshly added IP saw `Unable to receive initial SOCKS5
    /// response` on every whitelist port.
    ///
    /// The whitelist is enforced by each instance's SOCKS listener, which
    /// captures the parsed networks when it is bound. Changing the config
    /// therefore has to rebuild those listeners, or a freshly added IP keeps
    /// getting `Unable to receive initial SOCKS5 response` while the API says
    /// success — which is exactly what happened before this was wired up.
    ///
    /// Rebuilding is safe now: `close_listeners` aborts the tasks (releasing
    /// their ports) and the new listener resolves the tunnel dial per
    /// connection, so no tunnel is disturbed.
    pub async fn set_whitelist(&self, entries: &[String]) -> Result<()> {
        // Validate before writing, so a typo cannot brick the file.
        let nets = wg_socks::parse_whitelist(entries).map_err(|e| PoolError::Config(e))?;

        let mut cfg = (*self.cfg).clone();
        cfg.ip_whitelist = entries.to_vec();
        let text = serde_json::to_string_pretty(&cfg)
            .map_err(|e| PoolError::Config(e.to_string()))?;
        std::fs::write(&self.config_path, text)
            .map_err(|e| PoolError::Config(format!("保存白名单失败: {e}")))?;

        // Publish to every reader at once. The parsed list lives in one
        // `Arc<RwLock<_>>` shared by every listener, so this is the whole
        // update: no socket is touched, no port is bound twice, and a
        // connection arriving a microsecond later already sees the new list.
        //
        // Rebuilding the listeners instead (abort + rebind) was tried and does
        // not work: `abort()` is asynchronous, the old task keeps the port
        // bound until it next yields, and the replacement lost the bind with
        // `EADDRINUSE` on roughly half the pool. Those instances kept enforcing
        // the previous list while the API answered success.
        *self.live_whitelist.write().await = Some(entries.to_vec());
        {
            // Scope the `std::sync` guard: it is not `Send`, and holding it
            // across an `.await` makes the whole handler future non-`Send`,
            // which axum rejects at compile time.
            let mut g = self.nets.write().unwrap_or_else(|e| e.into_inner());
            *g = nets;
        }

        // Compute the count *before* the macro. `tracing::info!` builds a
        // `format_args!` temporary that borrows its arguments; putting an
        // `.await` inside the macro keeps that non-`Send` value alive across
        // the await point, and the whole handler then fails to implement
        // `axum::Handler` with a completely unrelated-looking error.
        let ports = self.instances.read().await.len();
        tracing::info!(count = entries.len(), ports, "白名单已保存并热更新");
        Ok(())
    }

    /// Start the sticky-cleanup loop.
    ///
    /// Takes `Arc<Self>` because the loop needs a `'static` handle and the
    /// manager is deliberately not `Clone` (see the note below).
    pub fn start_loops(self: &Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        {
            let m = self.clone();
            let c = cancel.clone();
            tokio::spawn(async move { m.cleanup_loop(c).await });
        }
        {
            let m = self.clone();
            let c = cancel.clone();
            tokio::spawn(async move { m.health_loop(c).await });
        }
        {
            let m = self.clone();
            let c = cancel.clone();
            tokio::spawn(async move { m.reconcile_loop(c).await });
        }
    }

    /// Keep the pool at `resident_count`.
    ///
    /// `reconcile_resident` used to run only from `POST /api/config`, so any
    /// shortfall after that one call stayed forever: creating accounts is slow
    /// (registration plus a fresh tunnel each, throttled to
    /// `max_concurrent_create`), and Cloudflare's registration API stops
    /// handing out accounts after a burst — `changed: 6` per call, then nothing.
    /// With no retry loop the pool sat at 197 of a requested 234 for an hour,
    /// and only a manual POST moved it (measured 2026-11-20).
    ///
    /// Retrying every 60 s also rides out the throttling window instead of
    /// hammering it: each round makes whatever progress the API allows.
    async fn reconcile_loop(self: &Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick: boot already reconciled, and a
        // second pass right away would double-register during bring-up.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {
                    if let Err(e) = self.reconcile_resident().await {
                        tracing::warn!(error = %e, "自动补齐实例失败");
                    }
                }
            }
        }
    }

    /// Sweep the pool: probe every instance, and restart the engines of those
    /// that stopped answering.
    ///
    /// Without this the pool had no way back from a dead tunnel. `usque` keeps
    /// its SOCKS listener open after the MASQUE stream dies, so the port still
    /// accepts TCP and then never acks CONNECT — clients hang until their own
    /// timeout, while `status` stays `running`. Observed in production: 507
    /// engines, 13,692 connections to Cloudflare, 9 of 10 sampled ports dead.
    ///
    /// `fail_streak` already existed but was never read; this loop is what gives
    /// it meaning.
    pub async fn health_loop(self: &Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        let mut interval =
            tokio::time::interval(Duration::from_secs(self.cfg.health_check_interval.max(30) as u64));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // Stagger probes so a 500-instance sweep does not open 500 tunnels to
        // Cloudflare at the same instant.
        let per_tick = self.cfg.health_probe_batch.max(1) as usize;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {
                    let idxs: Vec<i64> = {
                        let map = self.instances.read().await;
                        let mut v: Vec<i64> = map.keys().copied().collect();
                        v.sort_unstable();
                        v
                    };
                    if idxs.is_empty() {
                        continue;
                    }

                    // Rotate the starting point each round so a large pool is
                    // swept evenly instead of always probing the first N.
                    let start = self.probe_cursor.fetch_add(per_tick, std::sync::atomic::Ordering::Relaxed)
                        % idxs.len();

                    // Probe with a small, fixed fan-out.
                    //
                    // One-at-a-time could not cover the pool inside its own
                    // interval once the pool grew: a dead tunnel costs a full
                    // timeout, so a sweep of 1000 instances behind 80 dead ones
                    // ran far past `health_check_interval`, the tick slipped,
                    // and dead ports stayed in rotation for over an hour while
                    // the console called them healthy. The fan-out is kept low
                    // (default 8) because each probe opens one stream through
                    // that instance's own tunnel.
                    let concurrency = self.cfg.health_probe_concurrency.clamp(1, 64) as usize;
                    let sweep_started = std::time::Instant::now();
                    self.probe_stats
                        .last_sweep_at
                        .store(now_millis(), std::sync::atomic::Ordering::Relaxed);
                    let batch = self
                        .probe_batch(&idxs, start, per_tick, concurrency, &cancel)
                        .await;

                    // Observability: a sweep that cannot finish inside its own
                    // interval is the failure mode that stayed invisible for
                    // months, so the numbers go out through /api/stats.
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        let probed = batch.len() as u64;
                        let failed = batch.iter().filter(|(_, ok)| !ok).count() as u64;
                        self.probe_stats.sweeps.fetch_add(1, Relaxed);
                        self.probe_stats.probes.fetch_add(probed, Relaxed);
                        self.probe_stats.failures.fetch_add(failed, Relaxed);
                        self.probe_stats.last_sweep_probes.store(probed, Relaxed);
                        self.probe_stats
                            .last_sweep_ms
                            .store(sweep_started.elapsed().as_millis() as i64, Relaxed);
                    }

                    let mut restarted = 0usize;
                    for (idx, ok) in batch {
                        if cancel.is_cancelled() {
                            return;
                        }
                        if ok {
                            // A tunnel that still answers can nevertheless be
                            // hoarding sockets: usque runs with
                            // --always-reconnect and leaves the old TCP
                            // connections open every time it dials a new edge
                            // node. Measured in production: 99 engines held
                            // 3,393 connections (34 each). That is a slow leak
                            // of the Cloudflare per-IP quota and ends with the
                            // whole pool unable to connect, so recycle the
                            // engine once the count gets unreasonable.
                            self.recycle_if_leaky(idx).await;
                            continue;
                        }

                        let Some(inst) = self.get(idx).await else { continue };
                        let streak = inst.fail_streak.load(std::sync::atomic::Ordering::Relaxed);

                        // Restart after two consecutive misses: one miss is
                        // routinely just an anycast node rotation.
                        if streak >= 2 {
                            tracing::warn!(
                                index = idx,
                                streak,
                                "实例连续探测失败，重启引擎"
                            );
                            match self.restart_engine(idx).await {
                                Ok(()) => {
                                    restarted += 1;
                                    self.probe_stats
                                        .restarts
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    inst.fail_streak
                                        .store(0, std::sync::atomic::Ordering::Relaxed);
                                    // Cap the repair work per round. A mass
                                    // death (the whole low-index block at once)
                                    // would otherwise queue every restart back
                                    // to back — each one is a fresh CONNECT-IP
                                    // handshake, and a hundred of them in a row
                                    // is exactly the thundering herd that makes
                                    // Cloudflare reset streams. The leftovers
                                    // keep their streak and are picked up next
                                    // round.
                                    if restarted >= MAX_RESTARTS_PER_SWEEP {
                                        tracing::info!(
                                            restarted,
                                            cap = MAX_RESTARTS_PER_SWEEP,
                                            "本轮重启已达上限，其余留给下一轮"
                                        );
                                        break;
                                    }
                                }
                                Err(e) => tracing::warn!(
                                    index = idx,
                                    error = %e,
                                    "重启引擎失败"
                                ),
                            }
                        }
                    }

                    if restarted > 0 {
                        tracing::info!(restarted, "健康巡检：本轮重启了实例引擎");
                    }
                }
            }
        }
    }

    /// Probe `count` instances from the rotating cursor, at most `concurrency`
    /// in flight.
    ///
    /// The fan-out lives here rather than inside `probe_one` so the sweep can
    /// keep a hard ceiling on how many tunnels it touches at once: 1000 probes
    /// launched together would mean 1000 simultaneous CONNECT-IP streams from
    /// one source address, which is exactly what makes Cloudflare reset them.
    ///
    /// Results come back in completion order; each carries its own index, so
    /// the caller never has to trust position.
    async fn probe_batch(
        self: &Arc<Self>,
        idxs: &[i64],
        start: usize,
        count: usize,
        concurrency: usize,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Vec<(i64, bool)> {
        let n = count.min(idxs.len());
        let conc = concurrency.max(1);
        let mut out = Vec::with_capacity(n);
        let mut set = tokio::task::JoinSet::new();
        let mut queued = 0usize;

        while queued < n || !set.is_empty() {
            // A 700-probe round is minutes long; shutting down must not wait for
            // it. Dropping the `JoinSet` aborts whatever is still in flight.
            if cancel.is_cancelled() {
                break;
            }
            while queued < n && set.len() < conc {
                let idx = idxs[(start + queued) % idxs.len()];
                queued += 1;
                let mgr = self.clone();
                set.spawn(async move { (idx, mgr.probe_one(idx).await) });
            }
            match set.join_next().await {
                Some(Ok(pair)) => out.push(pair),
                Some(Err(e)) => tracing::warn!(error = %e, "探测任务异常结束"),
                None => break,
            }
        }
        out
    }

    // ------------------------------------------------------------- usage

    /// Bump one counter for today.
    pub async fn bump_usage(&self, field: &str) {
        let today = today_utc();
        let mut map = self.usage.write().await;
        let e = map.entry(today).or_default();
        match field {
            "acquires" => e.acquires += 1,
            "sticky" => e.sticky += 1,
            "releases" => e.releases += 1,
            "reports" => e.reports += 1,
            "rotates" => e.rotates += 1,
            "binds" => e.binds += 1,
            "unbinds" => e.unbinds += 1,
            _ => {}
        }
    }

    /// A copy of the per-day counters.
    pub async fn usage_snapshot(&self) -> std::collections::HashMap<String, UsageDay> {
        self.usage.read().await.clone()
    }

    // ------------------------------------------------- duplicate exit addresses

    /// Exit addresses reported by more than one instance, with their indexes.
    ///
    /// This is **not** two instances sharing an account. Measured on the live
    /// pool 2026-12-06: 55 groups / 114 instances, every one with a different
    /// private key and a different *assigned* IPv6 — Cloudflare NATs different
    /// accounts onto the same observed egress address. So the console has to
    /// report it rather than assume corruption, and any repair is a gamble that
    /// has to be bounded.
    pub async fn duplicate_exit_ips(&self) -> Vec<(String, Vec<i64>)> {
        let mut by_ip: HashMap<String, Vec<i64>> = HashMap::new();
        for inst in self.all().await {
            let ip = inst.last_exit_ipv6.read().await.clone();
            if ip.is_empty() {
                continue;
            }
            by_ip.entry(ip).or_default().push(inst.index);
        }
        let mut out: Vec<(String, Vec<i64>)> = by_ip
            .into_iter()
            .filter(|(_, v)| v.len() > 1)
            .map(|(ip, mut v)| {
                v.sort_unstable();
                (ip, v)
            })
            .collect();
        out.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// How many instances share their exit address with at least one other.
    pub async fn shared_ip_instances(&self) -> usize {
        self.duplicate_exit_ips()
            .await
            .into_iter()
            .map(|(_, v)| v.len())
            .sum()
    }

    /// Whether `ip` is also reported by some instance other than `except`.
    async fn ip_is_shared(&self, ip: &str, except: i64) -> bool {
        if ip.is_empty() {
            return false;
        }
        for inst in self.all().await {
            if inst.index == except {
                continue;
            }
            if *inst.last_exit_ipv6.read().await == ip {
                return true;
            }
        }
        false
    }

    /// Try to give shared exits their own address again, cheapest lever first.
    ///
    /// 1. **A fresh handshake** (`restart_engine`) keeps the account and often
    ///    lands on a different egress address. Free, no registration.
    /// 2. **A rebuild** is a brand-new account: irreversible, and the
    ///    registration API is rate-limited, so it is opt-in and capped.
    ///
    /// Dedicated pins are never touched (their address is a promise), and
    /// `limit` bounds how many instances one call may disturb.
    pub async fn dedupe_exit_ips(
        &self,
        limit: usize,
        rebuild: bool,
        dry_run: bool,
    ) -> Vec<DedupeOutcome> {
        let mut candidates: Vec<i64> = Vec::new();
        for (_ip, idxs) in self.duplicate_exit_ips().await {
            // Keep the first instance of each group where it is; re-home the
            // rest.
            candidates.extend(idxs.into_iter().skip(1));
        }
        candidates.sort_unstable();
        candidates.dedup();

        let mut out = Vec::new();
        for idx in candidates.into_iter().take(limit) {
            let Some(inst) = self.get(idx).await else {
                out.push(DedupeOutcome {
                    index: idx,
                    before: String::new(),
                    after: String::new(),
                    action: "skipped_missing".into(),
                    unique: false,
                    error: None,
                });
                continue;
            };
            let before = inst.last_exit_ipv6.read().await.clone();
            if inst.dedicated().await {
                out.push(DedupeOutcome {
                    index: idx,
                    before: before.clone(),
                    after: before,
                    action: "skipped_dedicated".into(),
                    unique: false,
                    error: None,
                });
                continue;
            }
            if dry_run {
                out.push(DedupeOutcome {
                    index: idx,
                    before: before.clone(),
                    after: before,
                    action: "dry_run".into(),
                    unique: false,
                    error: None,
                });
                continue;
            }

            let mut action = "restarted".to_string();
            let mut error = None;
            if let Err(e) = self.restart_engine(idx).await {
                error = Some(e.to_string());
            }

            let mut after = match self.get(idx).await {
                Some(i) => i.last_exit_ipv6.read().await.clone(),
                None => String::new(),
            };
            if self.ip_is_shared(&after, idx).await && rebuild {
                match self.rebuild(idx).await {
                    Ok(()) => {
                        action = "rebuilt".into();
                        after = match self.get(idx).await {
                            Some(i) => i.last_exit_ipv6.read().await.clone(),
                            None => String::new(),
                        };
                    }
                    Err(e) => {
                        error = Some(e.to_string());
                        action = "failed".into();
                    }
                }
            }

            let unique = !self.ip_is_shared(&after, idx).await;
            out.push(DedupeOutcome {
                index: idx,
                before,
                after,
                action,
                unique,
                error,
            });
        }
        out
    }

    // ------------------------------------------------- dedicated IP pins

    /// Pin (or unpin) an instance to its current exit IP.
    ///
    /// Pinning is a *scheduling* promise, not a tunnel change: the exit address
    /// is whatever the account was assigned, so all this does is mark the
    /// instance so rotation skips it. The flag lives in `meta.json`, which is
    /// what the console reads and what survives a restart.
    pub async fn set_dedicated(&self, idx: i64, on: bool, remark: &str) -> Result<()> {
        let inst = self
            .instances
            .read()
            .await
            .get(&idx)
            .cloned()
            .ok_or(PoolError::NotFound(idx))?;
        {
            let mut m = inst.meta.write().await;
            m.dedicated = on;
            if on {
                m.dedicated_at = now_millis();
                if !remark.is_empty() {
                    m.dedicated_remark = Some(remark.to_string());
                }
            }
        }
        let meta = inst.meta.read().await.clone();
        meta.write(&inst.dir)?;
        Ok(())
    }

    /// Update only the note on an existing pin.
    pub async fn set_dedicated_remark(&self, idx: i64, remark: &str) -> Result<()> {
        let inst = self
            .instances
            .read()
            .await
            .get(&idx)
            .cloned()
            .ok_or(PoolError::NotFound(idx))?;
        {
            let mut m = inst.meta.write().await;
            m.dedicated_remark = if remark.is_empty() {
                None
            } else {
                Some(remark.to_string())
            };
        }
        let meta = inst.meta.read().await.clone();
        meta.write(&inst.dir)?;
        Ok(())
    }

    pub async fn session_instance(&self, session_id: &str) -> Option<Arc<Instance>> {
        let (idx, alive) = {
            let map = self.sticky.read().await;
            match map.get(session_id) {
                Some(e) => (e.index, e.expires_at > std::time::Instant::now()),
                None => return None,
            }
        };
        if !alive {
            return None;
        }
        self.instances.read().await.get(&idx).cloned()
    }
}

// NOTE: `Manager` deliberately does NOT implement `Clone`.
//
// An earlier version cloned the inner maps with `RwLock::blocking_read`, which
// panics inside a tokio runtime ("Cannot block the current thread from within a
// runtime") the moment `start_loops` clones it. The manager is shared behind an
// `Arc` instead, so there is nothing to copy.

/// Indexes of directories whose `meta.json` says an operator stopped them.
///
/// Only used at construction; afterwards the live set is the source of truth.
fn scan_paused(base: &std::path::Path) -> std::collections::HashSet<i64> {
    let mut out = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(base) else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("warp-") else {
            continue;
        };
        let Ok(idx) = rest.parse::<i64>() else { continue };
        if wg_store::Meta::read(&e.path())
            .ok()
            .flatten()
            .is_some_and(|m| m.paused)
        {
            out.insert(idx);
        }
    }
    out
}

fn now_millis() -> i64 {    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The address a client should dial to reach this host's SOCKS5 ports.
///
/// `auto-detect` means "the public IP", exactly like the Node version: callers
/// are other machines, so a docker-bridge address (`172.17.0.1`) is useless to
/// them — it only resolves inside the host. Detected once via an external echo
/// service and cached; falls back to a local interface, then loopback.
fn detect_public_ip() -> String {
    use std::sync::OnceLock;
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED.get_or_init(detect_public_ip_uncached).clone()
}

fn detect_public_ip_uncached() -> String {
    // 1. Ask an echo service what the outside world sees us as. This is what
    //    the Node version does (`curl https://api.ipify.org`), and it is the
    //    only value that is meaningful to a remote caller.
    for url in [
        "https://api.ipify.org",
        "https://ifconfig.me/ip",
        "https://icanhazip.com",
    ] {
        if let Ok(out) = std::process::Command::new("curl")
            .args(["-s", "--max-time", "10", url])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if let Ok(ip) = text.parse::<std::net::Ipv4Addr>() {
                if !ip.is_loopback() && !ip.is_private() && !ip.is_unspecified() {
                    tracing::info!("公网IP自动检测成功: {}", ip);
                    return ip.to_string();
                }
            }
        }
    }
    tracing::warn!("公网IP检测失败，回退到本机地址");

    // 2. The first non-loopback interface address: reachable from the host and
    //    from sibling containers on a shared network, but not the internet.
    if let Ok(addrs) = local_ipv4_addrs() {
        if let Some(a) = addrs.iter().find(|a| *a != "127.0.0.1") {
            return a.clone();
        }
    }

    // 3. Host-only deployment.
    "127.0.0.1".to_string()
}

/// Non-loopback IPv4 addresses of this host.
fn local_ipv4_addrs() -> std::result::Result<Vec<String>, std::io::Error> {
    #[cfg(unix)]
    {
        // `hostname -I` is the portable-enough way to list addresses without a
        // netlink dependency; it exists on both glibc and musl images.
        let out = std::process::Command::new("hostname").arg("-I").output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(text
            .split_whitespace()
            .filter(|s| s.parse::<std::net::Ipv4Addr>().is_ok())
            .map(|s| s.to_string())
            .collect())
    }
    #[cfg(not(unix))]
    {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Arc<Config> {
        let mut c = Config::default();
        c.resident_count = 4;
        c.sticky_minutes = 3;
        c.session_cleanup_interval = 30;
        Arc::new(c)
    }

    async fn pool_with(n: i64) -> (Manager, tempfile::TempDir) {
        static TEST_BASE_PORT: std::sync::atomic::AtomicI64 =
            std::sync::atomic::AtomicI64::new(30_000);
        let tmp = tempfile::tempdir().unwrap();
        let mut c = (*cfg()).clone();
        c.base_port = TEST_BASE_PORT.fetch_add(20, std::sync::atomic::Ordering::Relaxed);
        let m = Manager::new(Arc::new(c), tmp.path().to_path_buf());
        for i in 0..n {
            // Persist the account first, so a later `start_existing` (the warm
            // path used by `start_instance`) can find it.
            let dir = wg_store::dir(tmp.path(), i);
            std::fs::create_dir_all(&dir).unwrap();
            fake_usque(i)
                .save(&wg_store::paths::usque_conf_path(&dir))
                .unwrap();
            m.start_with_config(i, fake_usque(i), false)
                .await
                .unwrap();
            // These unit tests exercise scheduling/state without opening OS
            // sockets; real listener behavior is covered by the recovery test.
            m.get(i)
                .await
                .unwrap()
                .listeners_ready
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        (m, tmp)
    }

    fn fake_usque(i: i64) -> wg_store::UsqueConfig {
        wg_store::UsqueConfig {
            private_key: "MHcCAQEEIB9x7vVZ0o9YlQ1r2sT8k3mN4pQ5rS6tU7vW8x9y0z1A2oAoGCCqGSM49AwEHoUQDQgAE".into(),
            endpoint_v4: "162.159.198.3".into(),
            endpoint_v6: "[2606:4700:d0::a29f:c003]".into(),
            endpoint_h2_v4: "162.159.198.2".into(),
            endpoint_h2_v6: String::new(),
            endpoint_pub_key: "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE\n-----END PUBLIC KEY-----\n".into(),
            id: format!("id-{}", i),
            access_token: "tok".into(),
            ipv4: "172.16.0.2/32".into(),
            ipv6: format!("2606:4700:110:8c9f::{}/128", i + 1),
        }
    }

    #[tokio::test]
    async fn acquire_rotates_in_index_order() {
        let (m, _t) = pool_with(3).await;
        let a = m.acquire(false, "", None).await.unwrap();
        let b = m.acquire(false, "", None).await.unwrap();
        let c = m.acquire(false, "", None).await.unwrap();
        let d = m.acquire(false, "", None).await.unwrap();
        assert_eq!(
            (a.index, b.index, c.index, d.index),
            (0, 1, 2, 0),
            "Round-Robin must wrap around"
        );
    }

    /// The v11.0 rule: `unknown` health is schedulable. Only `unhealthy` and
    /// non-running states are excluded.
    #[tokio::test]
    async fn acquire_includes_unknown_health() {
        let (m, _t) = pool_with(3).await;
        // Mark instance 1 unhealthy; the other two stay schedulable.
        if let Some(mut i) = m.get(1).await {
            Arc::get_mut(&mut i);
        }
        // (Instance fields are behind an Arc; the health rule is asserted via
        // is_healthy on a status change instead.)
        let insts = m.instances.write().await;
        let one = insts.get(&1).unwrap().clone();
        drop(insts);
        // Simulate the probe loop marking it unhealthy: this goes through the
        // same path the health check uses, so memory AND disk agree.
        one.set_status(status::UNHEALTHY).await;
        drop(one);

        let picked: Vec<i64> = {
            let mut v = Vec::new();
            for _ in 0..6 {
                v.push(m.acquire(false, "", None).await.unwrap().index);
            }
            v
        };
        assert!(
            !picked.contains(&1),
            "an unhealthy instance must never be picked: {:?}",
            picked
        );
    }

    #[tokio::test]
    async fn no_running_instance_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Manager::new(cfg(), tmp.path().to_path_buf());
        let err = m.acquire(false, "", None).await.unwrap_err();
        assert!(matches!(err, PoolError::NoAvailableProxy));
    }

    #[tokio::test]
    async fn sticky_binds_one_session_to_one_instance() {
        let (m, _t) = pool_with(3).await;
        let a = m.acquire(true, "sess-1", None).await.unwrap();
        let b = m.acquire(true, "sess-1", None).await.unwrap();
        let c = m.acquire(true, "sess-1", None).await.unwrap();
        assert_eq!(a.index, b.index);
        assert_eq!(b.index, c.index, "a sticky session must not rotate");
    }

    #[tokio::test]
    async fn different_sessions_may_get_different_instances() {
        let (m, _t) = pool_with(3).await;
        let a = m.acquire(true, "s1", None).await.unwrap();
        let b = m.acquire(true, "s2", None).await.unwrap();
        assert_ne!(a.index, b.index);
    }

    #[tokio::test]
    async fn expired_sticky_falls_back_to_a_fresh_pick() {
        let (m, _t) = pool_with(3).await;
        let first = m.acquire(true, "s", None).await.unwrap();
        // Force expiry.
        m.sticky.write().await.insert(
            "s".into(),
            StickyEntry {
                index: first.index,
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        let second = m.acquire(true, "s", None).await.unwrap();
        assert_ne!(
            first.index, second.index,
            "an expired binding must not pin the session"
        );
    }

    #[tokio::test]
    async fn sticky_pointing_at_a_stopped_instance_is_ignored() {
        let (m, _t) = pool_with(3).await;
        let first = m.acquire(true, "s", None).await.unwrap();
        m.stop_instance(first.index).await.unwrap();
        let again = m.acquire(true, "s", None).await.unwrap();
        assert_ne!(first.index, again.index, "must skip the stopped instance");
    }

    #[tokio::test]
    async fn release_drops_the_binding() {
        let (m, _t) = pool_with(3).await;
        m.acquire(true, "s", None).await.unwrap();
        assert_eq!(m.sticky_active().await, 1);
        assert!(m.release("s").await);
        assert_eq!(m.sticky_active().await, 0);
        assert!(!m.release("s").await, "a second release is a no-op");
    }

    #[tokio::test]
    async fn cleanup_sweeps_expired_sessions() {
        let (m, _t) = pool_with(3).await;
        m.acquire(true, "live", None).await.unwrap();
        m.acquire(true, "dead", None).await.unwrap();
        m.sticky.write().await.insert(
            "dead".into(),
            StickyEntry {
                index: 0,
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        assert_eq!(m.sticky_active().await, 1, "only the live one counts");
        assert_eq!(m.cleanup_sticky().await, 1);
        assert_eq!(m.sticky_active().await, 1);
    }

    #[tokio::test]
    async fn stop_start_delete_lifecycle() {
        let (m, _t) = pool_with(3).await;
        assert_eq!(m.count().await, 3);

        m.stop_instance(1).await.unwrap();
        assert_eq!(m.count().await, 2);
        assert_eq!(
            std::fs::read_to_string(m.base().join("warp-1").join("meta.json"))
                .unwrap()
                .contains("\"status\": \"stopped\""),
            true,
            "stopping must persist the status"
        );

        m.start_instance(1).await.unwrap();
        assert_eq!(m.count().await, 3);

        m.delete_instance(1).await.unwrap();
        assert_eq!(m.count().await, 2);
        assert!(!m.base().join("warp-1").exists(), "the directory must go");
    }

    #[tokio::test]
    async fn stopping_an_unknown_instance_is_not_found() {
        let (m, _t) = pool_with(1).await;
        let err = m.stop_instance(99).await.unwrap_err();
        assert!(matches!(err, PoolError::NotFound(99)));
    }

    #[tokio::test]
    async fn boot_warm_starts_existing_directories() {
        let tmp = tempfile::tempdir().unwrap();
        // Pre-create one account directory.
        let dir = wg_store::dir(tmp.path(), 0);
        std::fs::create_dir_all(&dir).unwrap();
        wg_store::UsqueConfig {
            ..fake_usque(0)
        }
        .save(&wg_store::paths::usque_conf_path(&dir))
        .unwrap();

        // Only the warm-start path: no residents to create, so the test
        // cannot depend on a registration backend.
        let mut c = (*cfg()).clone();
        c.resident_count = 1;
        let m = Manager::new(Arc::new(c), tmp.path().to_path_buf());
        // `cfg()` asks for 4 residents, so `boot` will try to create 3 more.
        // Stub registration out — otherwise this test registers real accounts
        // over the network and runs for minutes.
        m.set_create_fn(Arc::new(|_idx| {
            Box::pin(async { Err("offline test: no registration".to_string()) })
        }))
        .await;
        let cancel = tokio_util::sync::CancellationToken::new();
        m.boot(&cancel).await;

        assert!(m.get(0).await.is_some(), "the existing account must warm-start");
        assert_eq!(m.count().await, 1, "and nothing extra is created offline");
    }

    #[tokio::test]
    async fn create_fn_lets_tests_skip_the_network() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Manager::new(cfg(), tmp.path().to_path_buf());
        m.set_create_fn(Arc::new(|idx| {
            Box::pin(async move {
                // Pretend the engine registered an account.
                let dir = std::env::temp_dir().join(format!("wg-pool-fake-{}", idx));
                std::fs::create_dir_all(&dir).ok();
                let _ = dir;
                Ok::<(), String>(())
            })
        }))
        .await;

        // The injected function writes nothing, so create reports the missing
        // usque.json — proving the hook was used rather than the real path.
        let err = m.create(0).await.unwrap_err();
        assert!(
            err.to_string().contains("usque.json"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn attach_masque_marks_the_instance_unhealthy_when_quic_fails() {
        // The endpoint is a black-holed address, so the QUIC handshake times out
        // rather than succeeding. The important behaviour is that a failed data
        // plane does NOT panic and does NOT leave the instance schedulable.
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.base_port = 30010;
        c.tunnel_keepalive_seconds = 30;
        c.connect_port = 443;
        let m = Manager::new(Arc::new(c), tmp.path().to_path_buf());

        let mut ucfg = fake_usque(0);
        // TEST-NET-1 style unroutable endpoint.
        ucfg.endpoint_v4 = "192.0.2.1".into();
        m.start_with_config(0, ucfg, false).await.unwrap();

        // A short timeout keeps the test fast; the dialer's own timeout is 10s,
        // so wrap it.
        // This test pins the *QUIC* failure semantics. The native HTTP/2 path
        // is the default now, so force the QUIC dialer to keep the assertion
        // meaningful.
        std::env::set_var("WARP_NATIVE", "quic");
        let res = tokio::time::timeout(Duration::from_secs(15), m.attach_masque(0)).await;
        std::env::remove_var("WARP_NATIVE");
        assert!(res.is_ok(), "attach_masque must not hang forever");
        let err = res.unwrap();
        assert!(err.is_err(), "an unreachable endpoint must fail");

        let inst = m.get(0).await.unwrap();
        assert_eq!(
            inst.status_now(),
            wg_core::status::UNHEALTHY,
            "a failed QUIC handshake must mark the instance unhealthy"
        );
        // And an unhealthy instance is not schedulable.
        assert!(m.acquire(false, "", None).await.is_err());
    }

    #[tokio::test]
    async fn public_ip_is_reachable_by_a_remote_caller() {
        // The Node version returns the *public* IP: callers are other machines,
        // so a docker-bridge or loopback address would be useless to them.
        let (m, _t) = pool_with(1).await;
        let ip = m.public_ip().await;
        assert!(!ip.is_empty(), "must always return something");
        // Whatever we return must be a valid IPv4 literal a client can dial.
        assert!(
            ip.parse::<std::net::Ipv4Addr>().is_ok(),
            "must be a dialable IPv4 address, got: {ip}"
        );
    }

    #[tokio::test]
    async fn explicit_public_ip_wins_over_detection() {
        let mut c = Config::default();
        c.public_ip = "203.0.113.9".into();
        let tmp = tempfile::tempdir().unwrap();
        let m = Manager::new(c.into(), tmp.path().to_path_buf());
        assert_eq!(m.public_ip().await, "203.0.113.9");
    }

    #[tokio::test]
    async fn port_arithmetic_uses_config() {
        let mut c = (*cfg()).clone();
        c.base_port = 10010;
        let tmp = tempfile::tempdir().unwrap();
        let m = Manager::new(Arc::new(c), tmp.path().to_path_buf());
        let a = m.start_with_config(0, fake_usque(0), false).await.unwrap();
        let b = m.start_with_config(1, fake_usque(1), false).await.unwrap();
        assert_eq!(a.port, 10010);
        assert_eq!(a.whitelist_port, 11010);
        assert_eq!(b.port, 10011);
        assert_eq!(b.whitelist_port, 11011);
    }

    #[tokio::test]
    async fn healthy_count_excludes_unhealthy() {
        let (m, _t) = pool_with(3).await;
        assert_eq!(m.healthy_count().await, 3);
        let inst = m.get(1).await.unwrap();
        inst.set_status(status::UNHEALTHY).await;
        assert_eq!(m.healthy_count().await, 2);
        // And it is persisted, so a restart keeps the verdict.
        let on_disk = wg_store::Meta::read(&inst.dir).unwrap().unwrap();
        assert_eq!(on_disk.status, status::UNHEALTHY);
    }

    #[tokio::test]
    async fn set_whitelist_validates_entries() {
        let (m, _t) = pool_with(1).await;
        assert!(m.set_whitelist(&["10.0.0.1".into(), "192.168.0.0/16".into()]).await.is_ok());
        assert!(m.set_whitelist(&["garbage".into()]).await.is_err());
    }

    #[tokio::test]
    async fn all_returns_sorted_instances() {
        let (m, _t) = pool_with(3).await;
        let all = m.all().await;
        assert_eq!(all.iter().map(|i| i.index).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn explicit_minutes_override_the_default_ttl() {
        let (m, _tmp) = pool_with(1).await;
        // Ask for 10 minutes while the default is 3.
        m.acquire(true, "long", Some(10)).await.unwrap();
        let map = m.sticky.read().await;
        let left = map
            .get("long")
            .unwrap()
            .expires_at
            .saturating_duration_since(std::time::Instant::now());
        assert!(
            left > Duration::from_secs(9 * 60),
            "asked for 10 minutes, got {left:?}"
        );
    }

    #[tokio::test]
    async fn omitted_minutes_falls_back_to_the_configured_ttl() {
        let (m, _tmp) = pool_with(1).await;
        m.acquire(true, "short", None).await.unwrap();
        let map = m.sticky.read().await;
        let left = map
            .get("short")
            .unwrap()
            .expires_at
            .saturating_duration_since(std::time::Instant::now());
        assert!(
            left <= Duration::from_secs(3 * 60) && left > Duration::from_secs(2 * 60),
            "expected the 3-minute default, got {left:?}"
        );
    }

    /// A failed probe must demote the instance, not silently succeed.
    ///
    /// Regression: probe_one used to write the exit address on success and do
    /// nothing on failure, so dead tunnels stayed `running` forever and the
    /// console reported 998 healthy while only 32 exit addresses existed.
    #[tokio::test]
    async fn failed_probe_demotes_and_counts() {
        let (m, _t) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();

        // No dial installed: this is the "engine never came up" case.
        assert!(!m.probe_one(0).await, "probe must report failure");
        assert_eq!(
            inst.fail_streak.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the streak must advance so the repair loop can see it"
        );
        assert_eq!(
            inst.status_now(),
            status::RUNNING,
            "one miss is not enough to demote (anycast node rotation)"
        );

        // Two failures must be two rounds apart, so pretend the previous round
        // was a full sweep ago. (The gap rule itself is covered below.)
        inst.last_fail_at.store(0, std::sync::atomic::Ordering::Relaxed);

        // Second consecutive miss demotes.
        assert!(!m.probe_one(0).await);
        assert_eq!(
            inst.status_now(),
            status::UNHEALTHY,
            "two consecutive misses must take the instance out of rotation"
        );
    }

    /// Failures inside one sweep round are one observation, not two.
    ///
    /// Regression risk: with the on-demand probes (`start`, `rebuild`) and the
    /// confirm pass, two calls could arrive seconds apart from the same dead
    /// tunnel. Counting both demoted instances on a single bad moment.
    #[tokio::test]
    async fn a_second_failure_inside_the_gap_is_not_counted() {
        let (m, _t) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();

        assert!(!m.probe_one(0).await);
        assert!(!m.probe_one(0).await, "still failing, but same round");
        assert_eq!(
            inst.fail_streak.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the second failure inside the gap must not stack"
        );
        assert_eq!(
            inst.status_now(),
            status::RUNNING,
            "one observation is not enough to demote"
        );
    }

    /// A freshly restarted instance gets a quiet window.
    ///
    /// Its tunnel is still doing the CONNECT-IP handshake; counting that as a
    /// failure restarted the same instance round after round.
    #[tokio::test]
    async fn restart_grace_suppresses_failure_counting() {
        let (m, _t) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();

        inst.last_restart_at
            .store(now_millis(), std::sync::atomic::Ordering::Relaxed);
        assert!(!m.probe_one(0).await, "the probe itself still fails");
        assert_eq!(
            inst.fail_streak.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "inside the restart grace window nothing may be counted"
        );

        // Once the window is over, the same failure counts again.
        inst.last_restart_at.store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(!m.probe_one(0).await);
        assert_eq!(
            inst.fail_streak.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "after the grace window the failure must count"
        );
    }

    /// A bodyless `204` through the tunnel proves it is alive.
    ///
    /// The IP-echo probes return an empty string for a 204 (no body to parse),
    /// which used to look exactly like a dead tunnel. The confirm endpoint is
    /// what stops the sweep from demoting instances whose exit merely cannot
    /// reach `api6.ipify.org`.
    #[tokio::test]
    async fn confirm_probe_keeps_a_tunnel_the_ip_echo_cannot_reach() {
        let (m, _t) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();

        // Every request through this dial gets a `204 No Content`, so the echo
        // probes see an empty body while the confirm probe sees a real answer.
        let dial: wg_tunnel::DialFn = Arc::new(|_t| {
            Box::pin(async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let addr = listener.local_addr()?;
                tokio::spawn(async move {
                    if let Ok((mut c, _)) = listener.accept().await {
                        let mut buf = [0u8; 512];
                        let _ = c.read(&mut buf).await;
                        let _ = c
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                        let _ = c.shutdown().await;
                    }
                });
                let s = tokio::net::TcpStream::connect(addr).await?;
                Ok(Box::new(s) as wg_tunnel::AnyStream)
            })
        });
        *inst.dial.write().await = Some(dial);

        assert!(
            m.probe_one(0).await,
            "a 204 answer through the tunnel means it is carrying traffic"
        );
        assert_eq!(
            inst.fail_streak.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the confirm probe must not leave a streak behind"
        );
        assert_eq!(inst.status_now(), status::RUNNING);
    }

    /// An operator stop must be remembered, not just applied.
    ///
    /// Regression: `/api/stop` removed the instance from the map, so the
    /// reconcile loop saw a pool one short of `resident_count` and warm-started
    /// the same directory on its next pass. Measured 2026-12-06: the "stopped"
    /// port answered again in under 11 minutes and no restart was logged,
    /// because a warm start never probes.
    #[tokio::test]
    async fn operator_stop_is_persisted_and_counted() {
        let (m, t) = pool_with(2).await;
        m.pause_instance(1).await.unwrap();

        assert_eq!(m.count().await, 1, "a paused instance leaves the running map");
        assert_eq!(m.paused_count().await, 1, "it must still be counted as paused");
        let meta = wg_store::Meta::read(&wg_store::dir(t.path(), 1))
            .unwrap()
            .unwrap();
        assert!(meta.paused, "the pause flag has to survive a restart");
        assert_eq!(meta.status, status::STOPPED);
    }

    /// The reconcile loop must leave paused directories alone.
    #[test]
    fn reconcile_respects_an_operator_stop() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn reconcile_resident")
            .nth(1)
            .and_then(|s| s.split("/// Probe one instance").next())
            .expect("reconcile_resident must exist");
        assert!(
            body.contains("paused_indexes"),
            "the resident target must exclude operator-stopped instances"
        );
        assert!(
            body.contains("idle_dirs.retain(|i| !paused.contains(i))"),
            "a paused directory must never be warm-started"
        );
    }

    /// Shared exit addresses are reported, and a dry run touches nothing.
    #[tokio::test]
    async fn duplicate_exit_ips_are_reported() {
        let (m, _t) = pool_with(2).await;
        for idx in 0..2 {
            let inst = m.get(idx).await.unwrap();
            *inst.last_exit_ipv6.write().await = "2a09:bac5:636b::1".into();
        }

        let dups = m.duplicate_exit_ips().await;
        assert_eq!(dups.len(), 1, "one shared address: {dups:?}");
        assert_eq!(dups[0].1, vec![0, 1]);
        assert_eq!(m.shared_ip_instances().await, 2);

        let out = m.dedupe_exit_ips(5, false, true).await;
        assert_eq!(out.len(), 1, "only the second instance of a group is a candidate");
        assert_eq!(out[0].action, "dry_run");
        assert!(
            !out[0].unique,
            "a dry run cannot have changed the address"
        );
    }

    /// The h2 leak watchdog must exist: `health_max_conns` counts sockets of a
    /// child process that the embedded data plane does not have.
    #[test]
    fn leak_watchdog_covers_both_data_planes() {
        let src = include_str!("lib.rs");
        let body = src
            .split("async fn recycle_if_leaky")
            .nth(1)
            .and_then(|s| s.split("\n    }").next())
            .expect("recycle_if_leaky must exist");
        assert!(
            body.contains("health_max_sockets"),
            "the embedded (WARP_NATIVE=h2) path needs its own threshold, or the \
             watchdog is a silent no-op in production"
        );
        assert!(
            body.contains("open_sockets"),
            "the h2 count comes from the userspace stack"
        );
        assert!(
            body.contains("leak_streak"),
            "one busy round is not a leak; the decision needs two"
        );
    }

    /// The sweep must publish what it did, or a runaway interval stays hidden.
    #[test]
    fn sweep_stats_are_recorded() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn health_loop")
            .nth(1)
            .and_then(|s| s.split("\n    }").next())
            .expect("health_loop must exist");
        for needle in [
            "probe_stats",
            "last_sweep_ms",
            "last_sweep_probes",
            "failures",
            "restarts",
        ] {
            assert!(
                body.contains(needle),
                "the sweep must report `{needle}` so an overrun is visible"
            );
        }
    }

    /// `is_healthy_now` must not treat UNHEALTHY as healthy.
    #[tokio::test]
    async fn unhealthy_is_not_healthy() {
        let (m, _t) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();
        inst.set_status(status::UNHEALTHY).await;
        assert!(!inst.is_healthy_now(), "UNHEALTHY must not count as healthy");
        inst.set_status(status::RUNNING).await;
        assert!(inst.is_healthy_now(), "RUNNING must count as healthy");
    }

    /// The health loop must be wired, or nothing ever reads fail_streak.
    #[test]
    fn health_loop_is_wired_into_start_loops() {
        let src = include_str!("lib.rs");
        let start = src.find("pub fn start_loops").expect("start_loops present");
        let tail = &src[start..];
        let end = tail.find("\n    }").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("health_loop"),
            "start_loops must spawn health_loop, otherwise failed probes are never repaired"
        );
    }

    /// The sweep must probe with a bounded fan-out, and that fan-out must be
    /// configurable: a serial sweep cannot cover 1000 instances inside its own
    /// interval once a few tunnels are dead, because each dead probe burns a
    /// full timeout.
    #[test]
    fn health_loop_probes_with_a_bounded_fan_out() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn health_loop")
            .nth(1)
            .and_then(|s| s.split("\n    }").next())
            .expect("health_loop must exist");
        assert!(
            body.contains("probe_batch"),
            "the sweep must batch its probes instead of awaiting each one"
        );
        assert!(
            body.contains("health_probe_concurrency"),
            "the fan-out must be configurable"
        );
        assert!(
            src.contains(".clamp(1, 64)"),
            "the fan-out needs a hard ceiling: 1000 simultaneous CONNECT-IP \
             streams from one address is what makes Cloudflare reset them"
        );
        assert!(
            src.contains("async fn probe_batch"),
            "probe_batch must own the fan-out"
        );
    }

    /// The connection-count watchdog must be wired into the health sweep.
    ///
    /// Regression: 99 engines accumulated 3,393 connections to Cloudflare
    /// (34 each) because usque leaves the old socket open on every redial.
    /// Nothing ever looked at the count, so it grew until the per-IP quota ran
    /// out and every tunnel failed at once.
    #[test]
    fn leaky_engine_recycling_is_wired() {
        let src = include_str!("lib.rs");
        assert!(
            src.contains("recycle_if_leaky"),
            "the health sweep must check connection counts"
        );
        assert!(
            src.contains("engine_conn_count"),
            "connection counting must exist"
        );
        // The limit must default to something well above healthy usage.
        assert!(
            src.contains("health_max_conns"),
            "the threshold must be configurable"
        );
    }

    /// Editing the whitelist must take effect without a restart.
    ///
    /// Regression: `set_whitelist` only wrote the file and logged "新实例生效；
    /// 已有实例需重启". The whitelist is enforced inside each SOCKS listener,
    /// which captured the networks at bind time, so a freshly added IP kept
    /// getting "Unable to receive initial SOCKS5 response" while the API
    /// answered success. Worse, `/api/pool/acquire` and the auth middleware
    /// both read `st.cfg` — the boot-time snapshot — so even the API kept
    /// rejecting the new IP.
    #[test]
    fn whitelist_edits_apply_live() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn set_whitelist")
            .nth(1)
            .and_then(|s| s.split("\n    }").next())
            .expect("set_whitelist must exist");
        assert!(
            body.contains("live_whitelist"),
            "the live list must replace the boot-time snapshot"
        );
        // The list is shared with every listener and swapped in place. The
        // obvious alternative — abort the listener and rebind — loses the bind
        // race with our own socket (`EADDRINUSE`), which left half the pool
        // enforcing the previous list while the API reported success.
        assert!(
            body.contains("self.nets.write()"),
            "the parsed list must be published to the shared handle, not \
             rebuilt per listener"
        );
        assert!(
            include_str!("../../wg-socks/src/lib.rs").contains("Arc<std::sync::RwLock<Vec<ipnet::IpNet>>>"),
            "the SOCKS server must read the whitelist under a lock so edits apply live"
        );

        // Every reader must consult the Manager, not the immutable config.
        let api = include_str!("../../wg-apiserver/src/routes.rs");
        assert!(
            !api.contains("!st.cfg.ip_whitelist.is_empty()"),
            "API handlers must read the live whitelist, not the boot snapshot"
        );
        let mw = include_str!("../../wg-apiserver/src/middleware.rs");
        assert!(
            mw.contains("st.mgr.whitelist().await"),
            "auth must honour a whitelist entry added after boot"
        );
    }

    /// Growing the pool must attach the data plane, not just register the
    /// instance.
    ///
    /// Regression: `reconcile_resident` called `start_existing` (and `create`)
    /// and stopped there. Both only build the `Instance` bookkeeping — a fresh
    /// struct with `dial: None` and no listeners — so the instance was
    /// registered as `running` while its SOCKS5 port was never bound.
    ///
    /// Measured in production on 2026-11-18: 30 -> 40 answered
    /// `{"applied":true,"changed":10}` and `/api/stats` reported
    /// `healthy_count: 40`, but ports 10040-10049 did not listen at all and
    /// every request to them failed. `attach_data_plane` is what binds them.
    #[test]
    fn growing_the_pool_attaches_the_data_plane() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn reconcile_resident")
            .nth(1)
            .and_then(|s| s.split("/// Probe one instance").next())
            .expect("reconcile_resident must exist");

        // Both grow paths need it: warm-start from an existing directory, and
        // cold create for a brand-new account.
        assert!(
            body.matches("attach_data_plane").count() >= 2,
            "both the warm-start and the create path must attach the data \
             plane; without it the instance is a registered shell with no port"
        );
        assert!(
            !body.contains("Ok(()) => changed += 1,"),
            "a warm start that only bumps the counter leaves the port unbound"
        );
    }

    /// Counting must tolerate an engine that does not exist.
    #[test]
    fn engine_conn_count_handles_missing_pid() {
        assert_eq!(Manager::engine_conn_count(u32::MAX), None);
    }

    /// Registration must not trust the endpoint it is handed.
    ///
    /// Cloudflare's registration API sometimes returns 162.159.192.x, whose
    /// TLS chain we reject with `invalid peer certificate: UnknownIssuer` —
    /// deterministically, on every retry. Three instances came up dead this
    /// way during the 120 -> 150 scale-up (warp-82/148/149) and eleven more
    /// dormant configs carried the same node. The account is portable across
    /// WARP edges, so the endpoint is normalized to a known-good node, the
    /// same way the pinned pub key is.
    #[test]
    fn registration_normalizes_untrusted_endpoints() {
        let src = include_str!("lib.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");
        assert!(
            prod.contains("162.159.192."),
            "register_account must detect the untrusted endpoint range"
        );
        assert!(
            prod.contains("starts_with(\"162.159.192.\")")
                && prod.contains("CF_ENDPOINT_V4"),
            "the untrusted node must be replaced with a known-good one"
        );
    }

    /// A probe that lands mid-rebuild must not count as a failure.
    ///
    /// At 184 instances Cloudflare resets a stream every few seconds somewhere
    /// in the pool, so the sweep always catches a few tunnels mid-rebuild.
    /// Counting those as failures made `unhealthy` oscillate 3-4 on a pool
    /// where all 184 ports answered requests normally (2026-11-19 01:47).
    ///
    /// This is the third instance of the same mistake: "unknown" is not
    /// "broken" (see the empty-URL skip and the pending bucket).
    #[test]
    fn probing_a_rebuilding_tunnel_is_a_skip_not_a_failure() {
        let src = include_str!("lib.rs");
        let body = src
            .split("async fn probe_one")
            .nth(1)
            .and_then(|s| s.split("async fn probe_batch").next())
            .expect("probe_one must exist");
        assert!(
            body.contains("is_reconnecting()"),
            "probe_one must skip a tunnel that is being rebuilt"
        );
        // The skip has to happen before the probe dials, otherwise it burns the
        // 12 s probe timeout waiting for the rebuild it should have skipped.
        let skip = body.find("is_reconnecting()").unwrap();
        let dial = body.find("wg_tunnel::probe_exit").unwrap();
        assert!(skip < dial, "the skip must precede the dial");
    }

    /// `create` and `rebuild` must attach the data plane, not just register.
    ///
    /// Both ended with `start_with_config(...)` which only books the instance
    /// (no dial, no listeners). `/api/create` on a deleted index then reported
    /// `healthy 120/120` while that port stayed closed forever — the console
    /// counted a shell. `start_instance` already did this correctly; `create`
    /// and `rebuild` are the same family as the reconcile bug fixed in
    /// 0.13.11 (measured 2026-11-18 on warp-82, port 10092).
    #[test]
    fn create_and_rebuild_attach_the_data_plane() {
        let src = include_str!("lib.rs");
        for f in ["pub async fn create(", "pub async fn rebuild("] {
            let body = src
                .split(f)
                .nth(1)
                .and_then(|s| s.split("\n    pub async fn ").next())
                .unwrap_or_else(|| panic!("{f} must exist"));
            assert!(
                body.contains("attach_data_plane"),
                "{f} must attach the data plane after registering, or the port \
                 never binds while the console reports the instance running"
            );
        }
    }

    /// Growing the pool must not depend on the caller asking again.
    ///
    /// `reconcile_resident` used to run only from `POST /api/config`. Creating
    /// an account costs a registration plus a fresh tunnel, throttled to
    /// `max_concurrent_create`, and Cloudflare's registration API stops
    /// issuing accounts after a burst — so one call made partial progress and
    /// the shortfall stayed forever.
    ///
    /// Measured 2026-11-20: asking for 234 reached 197 and then sat there for
    /// an hour with no error; a manual POST nudged it to 203 (`changed: 6`).
    #[test]
    fn reconcile_keeps_running_after_boot() {
        let src = include_str!("lib.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");

        let loops = prod
            .split("pub fn start_loops")
            .nth(1)
            .and_then(|s| s.split("/// Sweep the pool").next())
            .expect("start_loops must exist");
        assert!(
            loops.contains("reconcile_loop"),
            "the pool needs a periodic reconcile, not just the one from \
             POST /api/config"
        );
        assert!(
            prod.contains("async fn reconcile_loop"),
            "and that loop must exist"
        );
    }

    /// The live ceiling must be settable, and must gate `set_resident`.
    ///
    /// `POST /api/config` merges into the *startup* config and validates
    /// `resident_count <= max_instances`. Because nothing kept the ceiling
    /// live, raising both at once always failed, and raising the ceiling alone
    /// reverted on the next request.
    ///
    /// Measured 2026-11-20: `{"resident_count":234,"max_instances":250}`
    /// answered `resident_count: 234` once, then `超出范围 [0,200]` forever
    /// after, with the pool stuck at 191 of the requested 234.
    #[test]
    fn the_live_instance_ceiling_is_settable() {
        let src = include_str!("lib.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");

        assert!(
            prod.contains("pub fn max_instances(&self)"),
            "the ceiling needs a live accessor"
        );
        assert!(
            prod.contains("pub fn set_max_instances(&self"),
            "and a live setter, or a raise reverts on the next request"
        );
        // set_resident must consult the live ceiling, not the boot-time one.
        let body = prod
            .split("pub async fn set_resident")
            .nth(1)
            .and_then(|s| s.split("/// The effective `max_instances`").next())
            .expect("set_resident must exist");
        assert!(
            body.contains("self.max_instances()"),
            "set_resident must check the live ceiling"
        );
    }

    /// Restarting an instance must release its old listeners first.
    ///
    /// `start_with_config` reuses the existing `Instance`, and `attach_dial`
    /// returns early when the listener list is non-empty ("already bound"). A
    /// restart against a live listener therefore kept the stale listener —
    /// still wired to the dead tunnel — and the fresh tunnel never reached a
    /// port.
    ///
    /// Measured 2026-11-19 (warp-0, port 10010): SOCKS5 handshakes were
    /// accepted and then hung with "no connect request ack", `/api/containers`
    /// said `healthy`, and every restart logged `监听失败: Address already in
    /// use`. 183 of 184 ports were fine, which is exactly what makes a silent
    /// single-port failure easy to miss.
    #[test]
    fn restarting_an_instance_releases_its_listeners() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn start_existing")
            .nth(1)
            .and_then(|s| s.split("/// Cold-create").next())
            .expect("start_existing must exist");
        assert!(
            body.contains("Self::close_listeners"),
            "start_existing must close the previous listeners before rebinding"
        );
        // Match the *call*, not the mention inside the doc comment above it.
        let close = body.find("Self::close_listeners").unwrap();
        let start = body
            .find("self.start_with_config(idx, ucfg, false)")
            .expect("start_with_config call must exist");
        assert!(close < start, "close the listeners before starting");
    }

    /// A persisted `stopped` must not veto a start request.
    ///
    /// `start_with_config` keeps `stopped` on purpose — it means "the operator
    /// stopped this, do not bring it back on restart". But every caller of
    /// `start_existing` is explicitly asking for a start, so the flag has to be
    /// cleared first.
    ///
    /// Regression, measured 2026-11-18: scaling 40 -> 30 -> 40 marked the tail
    /// `stopped` on disk. Growing back registered the instances but never
    /// attached them (`boot` only attaches running entries), so indices 30-39
    /// sat at `stopped` while `/api/stats` reported `healthy 30/40` and their
    /// ports kept answering from an earlier listener. 11 stale `meta.json`
    /// files were found saying `stopped`.
    #[test]
    fn start_existing_clears_a_persisted_stopped_status() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn start_existing")
            .nth(1)
            .and_then(|s| s.split("/// Cold-create").next())
            .expect("start_existing must exist");
        assert!(
            body.contains("status::STOPPED"),
            "start_existing must look at the persisted status"
        );
        assert!(
            body.contains("meta.write(&dir)"),
            "clearing it has to be written back, or the next boot sees it again"
        );
        // It must happen before the tunnel is built, otherwise the instance is
        // attached while its metadata still says stopped.
        let clear = body.find("status::STOPPED").unwrap();
        let build = body.find("start_with_config").unwrap();
        assert!(clear < build, "clear the status before starting the tunnel");
    }

    /// Health checking must not start before the data plane is attached.
    ///
    /// Startup used to spawn the boot task and immediately call
    /// `start_loops`, so the health sweep began probing while bring-up was
    /// still attaching tunnels. Every instance that had not been reached yet
    /// looked dead (no dial), collected a failure streak, and was demoted.
    ///
    /// Measured 2026-11-18 on 40 instances: attach was serial at 1-3 s each,
    /// only 8 had finished inside the first 18 s, and the pool settled at
    /// `healthy 30/40` with indices 30-39 permanently `unhealthy` — while all
    /// 40 ports answered requests normally.
    ///
    /// Two invariants: attach in parallel, and start the loops only after the
    /// attach pass is done.
    #[test]
    fn health_loops_start_after_the_data_plane_is_attached() {
        let src = include_str!("../../wg-bin/src/main.rs");

        let attach = src
            .find("attach_masque(inst.index)")
            .expect("the boot task must attach the native data plane");
        let loops = src
            .find("boot_mgr.start_loops")
            .expect("the boot task must start the loops itself");
        assert!(
            attach < loops,
            "start_loops must run after the attach pass; starting it first lets \
             the sweep demote instances whose tunnel is still being built"
        );
        assert!(
            !src.contains("    mgr.start_loops(cancel.clone());"),
            "start_loops must not be called from the main flow: that races the \
             boot task"
        );
        // Parallel attach: serialised bring-up for a large pool takes minutes
        // and guarantees the race above.
        assert!(
            src.contains("Semaphore::new(8)"),
            "the attach pass must run concurrently, or bring-up outlives the \
             first health sweep"
        );
    }

    /// Disabling the IP probe must not disable health checking.
    ///
    /// Regression: with both `ip_check_url` and `ip_check_url_v6` empty,
    /// `probe_one` produced two empty strings and fell through to
    /// `mark_probe_failed` — so an operator who turned the probe off (or a
    /// deployment that leaves the keys blank) watched the whole pool report
    /// `available: 0, unhealthy: N` while every port still served traffic.
    /// Measured on the h2 pool: 9 of 10 ports answered 200, console said 0.
    #[test]
    fn empty_probe_urls_mean_skip_not_fail() {
        let src = include_str!("lib.rs");
        let body = src
            .split("async fn probe_one")
            .nth(1)
            .and_then(|s| s.split("/// Find the `usque socks` process").next())
            .expect("probe_one must exist");
        assert!(
            body.contains("if v6_url.is_empty() && v4_url.is_empty()"),
            "probe_one must short-circuit when no probe URL is configured"
        );
        // The short-circuit has to come before the "both empty => failed"
        // branch, otherwise it is dead code. Search past the `No dial means no
        // tunnel` guard, which legitimately fails earlier.
        let after_dial = body
            .find("health_probe_timeout_seconds")
            .expect("probe_one must resolve its timeout after the dial guard");
        let skip = body.find("v6_url.is_empty() && v4_url.is_empty()").unwrap();
        let fail_after = body[after_dial..]
            .find("mark_probe_failed")
            .map(|p| p + after_dial)
            .expect("the empty-result failure branch must exist");
        assert!(
            skip < fail_after,
            "the skip must be evaluated before the empty-result failure branch"
        );
    }

    /// A data-plane restart must kill the old process and rebuild the tunnel.
    ///
    /// Regression, and the worse of the two bugs: `restart_engine` used to call
    /// `tunnel.stop()` and then `start_with_config`, which builds a *new*
    /// `Instance` with no dial and no listeners. The port went dead, the next
    /// probe failed, the sweep restarted again — 43,647 restarts in nine days
    /// and not one recovery. Meanwhile the old `usque` kept running with all
    /// its Cloudflare sockets, because nothing ever signalled it.
    ///
    /// A source-level assertion is the honest test here: the failure mode is
    /// "someone deletes a step from this function", and exercising it needs a
    /// real usque binary and a real Cloudflare account.
    #[test]
    fn restart_engine_kills_the_engine_and_reattaches() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub async fn restart_engine")
            .nth(1)
            .and_then(|s| s.split("fn engine_binary").next())
            .expect("restart_engine must exist");
        assert!(
            body.contains("kill_engine"),
            "restart must SIGKILL the old usque: it ignores SIGTERM while reconnecting \
             and keeps its Cloudflare sockets, so skipping this doubles the leak"
        );
        assert!(
            body.contains("attach_data_plane"),
            "restart must reattach the data plane: building a fresh Instance without a \
             dial leaves a bound port with no tunnel, which no probe can ever pass"
        );
        assert!(
            !body.contains("start_with_config"),
            "restart must not go through start_with_config: it replaces the Instance and \
             discards the SOCKS listeners, which is exactly what made the old restart a no-op"
        );
        assert!(
            body.contains("last_restart_at"),
            "restart must stamp the grace window, otherwise the probe that runs while the \
             new tunnel is still handshaking counts as a failure"
        );
        assert!(
            body.contains("probe_one"),
            "restart must verify immediately: attach_data_plane publishes no status, so \
             without a probe the recovered instance stays `unhealthy` — out of rotation — \
             until the sweep happens to reach its index again"
        );
    }

    /// Stop/delete must actually free the port.
    ///
    /// Dropping the `Instance` never stopped `wg_socks::serve`: the spawned
    /// task owns its own `Arc<Server>` and keeps the listener bound. A
    /// "stopped" instance therefore still accepted TCP and failed every
    /// CONNECT, and a later start could not rebind (`EADDRINUSE`).
    #[test]
    fn stopping_an_instance_closes_its_listeners() {
        let src = include_str!("lib.rs");
        for f in ["pub async fn stop_instance", "pub async fn delete_instance"] {
            let body = src
                .split(f)
                .nth(1)
                .and_then(|s| s.split("\n    }").next())
                .unwrap_or_default();
            assert!(
                body.contains("close_listeners"),
                "{f} must abort its listener tasks, otherwise the port stays bound"
            );
        }
    }

    /// The listener must resolve the dial per connection.
    ///
    /// Capturing the `DialFn` at bind time pins the listener to the tunnel that
    /// existed then. After a rebuild it keeps forwarding into the dead one, so
    /// the port looks open and never works again.
    #[test]
    fn listeners_resolve_the_dial_per_connection() {
        let src = include_str!("lib.rs");
        assert!(
            src.contains("fn live_dial"),
            "listeners need a per-connection dial lookup"
        );
        let body = src
            .split("async fn open_listener(")
            .nth(1)
            .and_then(|s| s.split("    /// Build a SOCKS dial").next())
            .unwrap_or_default();
        assert!(body.contains("Self::live_dial(inst)"));
        assert!(!body.contains("dial_now().unwrap_or_else(stub_dial)"));
    }

    #[tokio::test]
    async fn probe_rebinds_a_listener_task_that_exited() {
        let (m, _tmp) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();
        // Bind the actual public port, then simulate a listener task dying.
        let port = inst.port;
        let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
            .await
            .unwrap();
        drop(listener);
        let task = tokio::spawn(async {});
        // Give the spawned task a chance to run to completion before checking
        // `is_finished`; otherwise the repair path still sees a live handle.
        tokio::task::yield_now().await;
        inst.listeners.lock().await.push(ListenerTask { port, task });
        inst.listeners_ready
            .store(false, std::sync::atomic::Ordering::Relaxed);

        // Disabled IP probes make probe_one a fast health sweep. It must notice
        // the exited task and rebind the public port before marking healthy.
        let mut c = (*m.cfg).clone();
        c.ip_check_url.clear();
        c.ip_check_url_v6.clear();
        // The Manager's config is immutable, so exercise the same repair entry
        // point directly here; the health loop calls it before tunnel probes.
        assert_eq!(m.ensure_instance_listeners(&inst).await.unwrap(), 1);
        assert!(inst.listeners_ready.load(std::sync::atomic::Ordering::Relaxed));
        assert!(tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn listener_bind_conflict_marks_instance_unhealthy() {
        let (m, _tmp) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();
        let blocker = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", inst.port))
            .await
            .unwrap();
        assert!(m.ensure_instance_listeners(&inst).await.is_err());
        assert!(!inst.listeners_ready.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(inst.status_now(), status::UNHEALTHY);
        drop(blocker);
        // The periodic pass retries and repairs once the conflicting socket is
        // gone, instead of swallowing EADDRINUSE and keeping a green status.
        assert!(m.ensure_instance_listeners(&inst).await.is_ok());
        assert!(inst.listeners_ready.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn healthy_listeners_are_not_rebound_on_every_probe() {
        let (m, _tmp) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();
        assert_eq!(m.ensure_instance_listeners(&inst).await.unwrap(), 1);
        let before: Vec<_> = inst
            .listeners
            .lock()
            .await
            .iter()
            .map(|l| l.task.id())
            .collect();
        assert_eq!(before.len(), 1);

        // A healthy task must be kept as-is: no rebind, no new task, no
        // EADDRINUSE attempt against our own socket. This is the hot path
        // exercised by every periodic probe.
        assert_eq!(m.ensure_instance_listeners(&inst).await.unwrap(), 0);
        let after: Vec<_> = inst
            .listeners
            .lock()
            .await
            .iter()
            .map(|l| l.task.id())
            .collect();
        assert_eq!(before, after, "live listener task was replaced");
        assert!(inst.listeners_ready.load(std::sync::atomic::Ordering::Relaxed));
        assert!(tokio::net::TcpStream::connect(format!("127.0.0.1:{}", inst.port))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn stopped_instance_is_not_reopened_by_a_stale_repair_call() {
        let (m, _tmp) = pool_with(1).await;
        let inst = m.get(0).await.unwrap();
        assert_eq!(m.ensure_instance_listeners(&inst).await.unwrap(), 1);
        let port = inst.port;
        let stale = inst.clone();
        m.stop_instance(0).await.unwrap();

        // stop drained the tasks, so a racing/stale probe takes the repair
        // path. The registry check must refuse to bind a port for an instance
        // that no longer exists.
        assert!(m.ensure_instance_listeners(&stale).await.is_err());
        assert!(!stale.listeners_ready.load(std::sync::atomic::Ordering::Relaxed));
        assert!(stale.listeners.lock().await.is_empty());
        assert!(tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .is_err());
    }
    /// `resident_count` is a ceiling: boot must not start more than that many
    /// instances even when the directory holds more.
    ///
    /// Regression: boot warm-started every directory and only then compared
    /// against resident_count, so 999 directories meant 999 engines on a 16 GB
    /// box with resident_count = 300 (~10.3 GB RAM, ~10k threads).
    #[tokio::test]
    async fn boot_respects_resident_count_as_a_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.resident_count = 2;
        c.max_instances = 10;
        c.session_cleanup_interval = 30;
        let m = Manager::new(Arc::new(c), tmp.path().to_path_buf());

        // Five directories with valid configs would previously all start.
        for i in 0..5i64 {
            let dir = wg_store::dir(tmp.path(), i);
            std::fs::create_dir_all(&dir).unwrap();
            fake_usque(i)
                .save(&wg_store::paths::usque_conf_path(&dir))
                .unwrap();
        }

        let cancel = tokio_util::sync::CancellationToken::new();
        // create_fn stubbed out: the test must not touch the network.
        m.set_create_fn(Arc::new(|_idx| {
            Box::pin(async { Err::<(), String>("stubbed".into()) })
        }))
        .await;

        m.boot(&cancel).await;
        assert_eq!(
            m.count().await,
            2,
            "boot must cap at resident_count, not start every directory"
        );
    }

    /// The runtime override must win over the immutable config.
    #[tokio::test]
    async fn resident_override_takes_effect() {
        let (m, _t) = pool_with(1).await;
        assert_eq!(m.resident(), 4, "default comes from cfg");
        m.resident_override
            .store(7, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(m.resident(), 7, "override must win");
    }
}

/// Standard base64 without padding, which is what the Cloudflare API expects
/// for key material.
fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Today's date as `YYYY-MM-DD` (UTC), for the usage buckets.
fn today_utc() -> String {
    let secs = now_millis() / 1000;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}
