//! Shared state, sessions, and kernel-access helpers.
//!
//! Each **session** holds its own in-process lakearch instance (one
//! `LakearchKernel` on its own data dir) — the UI shows sessions as tabs. The
//! kernel's mutations take `&self` and are serialized by its internal `RwLock`,
//! so reads *and* writes run on the blocking pool (`spawn_blocking`). hatchery is
//! the §1.5 layer above lakearch: it computes/places/decides; lakearch only
//! stores/traverses/matches.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use lakearch_core::{
    gate, Capability, ContentId, Datum, GrantedScopes, Kernel as _, KernelError, LakearchKernel,
    RedbEdgeIndex, SnapshotToken,
};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::util::cid_hex;

/// The concrete in-process kernel (default redb engine), exactly as `lakearchd`
/// uses it.
pub type Kernel = LakearchKernel<RedbEdgeIndex>;

/// Configuration for the AI Traverser (the §1.5 compute layer driven by Claude).
#[derive(Clone)]
pub struct AiConfig {
    pub api_key: Option<String>,
    pub model: String,
    pub max_continuations: usize,
}

/// The per-session **view** (§11 projection parameters): the active read subject
/// plus the admin area grants. These are one logical datum — every read derives a
/// capability from *both*, and a view reset clears *both* — so they live behind a
/// single lock and are read/written as one atomic access, never through two
/// parallel locks that could tear (Atomare Zugriffe: one access point per entity,
/// no observable intermediate state).
#[derive(Default)]
struct View {
    /// Active read subject (§11): None ⇒ admin; Some ⇒ derived scopes (VANISH).
    subject: Option<ContentId>,
    /// Areas (§11) created in this session — granted to the admin projection.
    areas: HashSet<ContentId>,
}

/// One session = one isolated lakearch bestand (§2.3) + its own view state.
pub struct Session {
    pub sid: String,
    pub title: Mutex<String>,
    pub kernel: Arc<Kernel>,
    /// On-disk instance dir (removed when the session is dropped/reset).
    pub dir: PathBuf,
    /// The §11 view (subject + admin area grants) behind ONE lock, so a handler
    /// can never pair a subject from one instant with area grants from another.
    view: Mutex<View>,
    /// Shared event bus; this session tags its events with its `sid`.
    tx: broadcast::Sender<serde_json::Value>,
}

impl Session {
    /// Emit a live event tagged with this session's id (clients filter by tab).
    pub fn emit(&self, mut event: serde_json::Value) {
        if let Some(obj) = event.as_object_mut() {
            obj.insert("s".to_string(), json!(self.sid));
        }
        let _ = self.tx.send(event);
    }

    pub fn title(&self) -> String {
        self.title.lock().map(|t| t.clone()).unwrap_or_default()
    }
    pub fn register_area(&self, area: ContentId) {
        if let Ok(mut g) = self.view.lock() {
            g.areas.insert(area);
        }
    }
    /// The admin area grants alone (the AI tools authorize with just these).
    pub fn known_areas_vec(&self) -> Vec<ContentId> {
        self.view
            .lock()
            .map(|g| g.areas.iter().copied().collect())
            .unwrap_or_default()
    }
    /// The full view — subject *and* area grants — read in ONE atomic access, so
    /// the capability a handler derives can never combine a subject from one instant
    /// with area grants from another (no observable intermediate state).
    pub fn view_params(&self) -> (Option<ContentId>, Vec<ContentId>) {
        self.view
            .lock()
            .map(|g| (g.subject, g.areas.iter().copied().collect()))
            .unwrap_or((None, Vec::new()))
    }
    pub fn set_subject(&self, s: Option<ContentId>) {
        if let Ok(mut g) = self.view.lock() {
            g.subject = s;
        }
    }
    /// Reset the *view* (subject + admin area grants) in ONE atomic access — NOT
    /// the data (that is a session reset, which swaps in a fresh instance).
    pub fn clear_view(&self) {
        if let Ok(mut g) = self.view.lock() {
            g.subject = None;
            g.areas.clear();
        }
    }

    /// Run a closure against this session's kernel on the blocking pool.
    pub async fn read<T, F>(&self, f: F) -> Result<T, KernelError>
    where
        F: FnOnce(&Kernel) -> Result<T, KernelError> + Send + 'static,
        T: Send + 'static,
    {
        let kernel = Arc::clone(&self.kernel);
        tokio::task::spawn_blocking(move || f(&kernel))
            .await
            .map_err(|_| KernelError::Poisoned)?
    }
}

/// Owns all sessions. Tabs keep insertion order (a small Vec under a lock).
pub struct SessionManager {
    base: PathBuf,
    tx: broadcast::Sender<serde_json::Value>,
    sessions: RwLock<Vec<Arc<Session>>>,
    sid_ctr: AtomicU64,
    inst_ctr: AtomicU64,
}

impl SessionManager {
    pub fn new(base: PathBuf, tx: broadcast::Sender<serde_json::Value>) -> Self {
        SessionManager {
            base,
            tx,
            sessions: RwLock::new(Vec::new()),
            sid_ctr: AtomicU64::new(0),
            inst_ctr: AtomicU64::new(0),
        }
    }

    fn make_instance(&self, sid: &str, title: String) -> Result<Arc<Session>, KernelError> {
        let inst = self.inst_ctr.fetch_add(1, Ordering::SeqCst);
        let dir = self.base.join(format!("{sid}-{inst}"));
        std::fs::create_dir_all(&dir).map_err(|_| KernelError::Io)?;
        let kernel = Arc::new(LakearchKernel::open(&dir)?);
        Ok(Arc::new(Session {
            sid: sid.to_string(),
            title: Mutex::new(title),
            kernel,
            dir,
            view: Mutex::new(View::default()),
            tx: self.tx.clone(),
        }))
    }

    pub fn create(&self, title: Option<String>) -> Result<Arc<Session>, KernelError> {
        let n = self.sid_ctr.fetch_add(1, Ordering::SeqCst) + 1;
        let sid = format!("s{n}");
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("Session {n}"));
        let sess = self.make_instance(&sid, title)?;
        self.sessions
            .write()
            .map_err(|_| KernelError::Poisoned)?
            .push(Arc::clone(&sess));
        Ok(sess)
    }

    pub fn get(&self, sid: &str) -> Option<Arc<Session>> {
        self.sessions
            .read()
            .ok()?
            .iter()
            .find(|s| s.sid == sid)
            .cloned()
    }
    pub fn first(&self) -> Option<Arc<Session>> {
        self.sessions.read().ok()?.first().cloned()
    }
    pub fn list(&self) -> Vec<(String, String)> {
        self.sessions
            .read()
            .map(|v| v.iter().map(|s| (s.sid.clone(), s.title())).collect())
            .unwrap_or_default()
    }

    pub fn remove(&self, sid: &str) -> bool {
        let mut v = match self.sessions.write() {
            Ok(v) => v,
            Err(_) => return false,
        };
        if let Some(pos) = v.iter().position(|s| s.sid == sid) {
            let old = v.remove(pos);
            schedule_rm(old.dir.clone());
            true
        } else {
            false
        }
    }

    /// Swap in a fresh empty instance under the same sid (data wiped). The atomic
    /// swap under the write lock is the linearization point; the fresh instance is
    /// built outside the lock (disk I/O) to keep the critical section short. If the
    /// session was removed between reading its title and the swap, the freshly built
    /// instance is discarded *and its on-disk dir scheduled for removal* — never
    /// leaked. Exactly one path drops an instance's dir (`schedule_rm`), whether it
    /// is the superseded old instance or an unplaceable fresh one.
    pub fn reset(&self, sid: &str) -> Result<Option<Arc<Session>>, KernelError> {
        let title = {
            let v = self.sessions.read().map_err(|_| KernelError::Poisoned)?;
            match v.iter().find(|s| s.sid == sid) {
                Some(s) => s.title(),
                None => return Ok(None),
            }
        };
        let fresh = self.make_instance(sid, title)?;
        let mut v = self.sessions.write().map_err(|_| KernelError::Poisoned)?;
        match v.iter().position(|s| s.sid == sid) {
            Some(pos) => {
                let old = std::mem::replace(&mut v[pos], Arc::clone(&fresh));
                schedule_rm(old.dir.clone());
                Ok(Some(fresh))
            }
            None => {
                // Session removed concurrently (remove/reset raced this one); drop the
                // just-created instance's dir instead of leaking it on disk.
                schedule_rm(fresh.dir.clone());
                Ok(None)
            }
        }
    }
}

/// Best-effort, delayed removal of a dropped instance's dir (wait for in-flight
/// requests to release the kernel and its file handles).
fn schedule_rm(dir: PathBuf) {
    tokio::spawn(async move {
        for _ in 0..4 {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            if std::fs::remove_dir_all(&dir).is_ok() {
                break;
            }
        }
    });
}

/// The shared, cheaply-clonable application state.
#[derive(Clone)]
pub struct AppState {
    pub sessions: Arc<SessionManager>,
    /// Live event bus (WS). Events carry an `s` (session id) so tabs filter.
    pub tx: broadcast::Sender<serde_json::Value>,
    pub ai: Arc<AiConfig>,
    pub password: Option<String>,
    pub semantics_dir: String,
}

impl AppState {
    /// Emit an event that is not tied to a single session (e.g. tab list change).
    pub fn emit_global(&self, event: serde_json::Value) {
        let _ = self.tx.send(event);
    }

    /// Resolve the session for a request (`?s=<sid>`), falling back to the first.
    pub fn session(&self, sid: Option<&str>) -> Result<Arc<Session>, AppError> {
        let s = match sid {
            Some(id) => self.sessions.get(id),
            None => self.sessions.first(),
        };
        s.ok_or_else(|| AppError(anyhow::anyhow!("no such session")))
    }
}

/// Derive the read capability for a view (§11): a subject's gate when one is
/// active (VANISH for anything it may not read), else the admin projection over
/// the given areas. Every read — the graph, a single datum, AI orientation —
/// authorizes through this one path; there is no parallel authorize.
pub fn authorize_view(
    kernel: &Kernel,
    subject: Option<ContentId>,
    areas: Vec<ContentId>,
    snap: SnapshotToken,
) -> Result<Capability, KernelError> {
    match subject {
        Some(s) => kernel.authorize_subject(s, snap),
        None => kernel.authorize(GrantedScopes::from_scope_ids(areas), snap),
    }
}

/// Decode a single datum *through the gate* (§11): `None` on VANISH or absence
/// (indistinguishable, §11.3), otherwise the strict-decoded `Datum`.
pub fn decode_visible(
    kernel: &Kernel,
    id: ContentId,
    cap: &Capability,
    snap: SnapshotToken,
) -> Result<Option<Datum>, KernelError> {
    match kernel.get_by_content_id(id, cap, snap)? {
        None => Ok(None),
        Some(sealed) => match gate::open(&sealed, cap) {
            Some(visible) => Ok(Some(lakearch_core::strict_decode(visible.canonical_bytes())?)),
            None => Ok(None),
        },
    }
}

/// Render a gate-decoded datum as the canonical `{exists, kind, payload, owns}`
/// JSON. The single projection shared by the REST single-datum read and the AI
/// `get` tool, so both speak exactly one shape rather than diverging siblings.
pub fn visible_datum_json(decoded: Option<Datum>) -> Value {
    match decoded {
        None => json!({ "exists": false }),
        Some(d) => json!({
            "exists": true,
            "kind": if d.is_leaf() { "leaf" } else { "node" },
            "payload": d.payload().map(|p| String::from_utf8_lossy(p).to_string()),
            "owns": d.owns().map(|o| o.iter().map(|c| cid_hex(*c)).collect::<Vec<_>>()).unwrap_or_default(),
        }),
    }
}

/// Append a datum, also reporting whether it **deduplicated** (§5.3): the content
/// was already present, so the append collapsed onto the existing id instead of
/// writing anything new. This is the single append access every write path funnels
/// through — the REST handlers and the AI tools both reuse it, so there is exactly
/// one place, with one behavior (no parallel data path to the same entity).
///
/// Atomicity, stated honestly (§7.1/§13): `append` is the one atomic mutation and
/// the pool is the sole authority on new-vs-dedup — deciding it is a §1.3
/// content-equality match lakearch performs *inside* the write (surfaced in
/// aggregate as `dedup_hit_count`, and per-ingest by `federate`'s counts). This
/// §1.5 layer can only *observe* that decision from outside: it matches the content
/// id against the active set immediately before appending. The observation and the
/// append are two separate accesses, so a second in-process writer of the *same*
/// new datum could interleave between them and make both report "new". Only the
/// transient `node_added`-vs-`dedup` signal is affected; the graph refresh that
/// follows re-projects the committed bestand and is always correct. A strictly
/// atomic flag has to come from the pool returning it as part of `append` (a small,
/// domain-free kernel addition mirroring `federate`), never from re-deriving
/// pool-owned state up here — see the delivery report.
pub fn append_tracked(kernel: &Kernel, datum: &Datum) -> Result<(ContentId, bool), KernelError> {
    let id = ContentId::of_datum(datum);
    let existed = kernel.content_set()?.binary_search(&id).is_ok();
    let written = kernel.append(datum)?;
    debug_assert_eq!(written, id, "of_datum must match the kernel's content id (§K5)");
    Ok((written, existed))
}

/// Anything fallible in a handler maps to a 500 with a visibility-blind message.
pub struct AppError(pub anyhow::Error);

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(e: E) -> Self {
        AppError(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::warn!(error = %self.0, "request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": self.0.to_string() })),
        )
            .into_response()
    }
}
