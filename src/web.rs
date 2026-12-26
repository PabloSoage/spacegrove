//! Web interface and JSON API, for servers without a display.
//!
//! It listens on 127.0.0.1 by default. With `--token` (or `SPACEGROVE_TOKEN`) every request for
//! data needs `Authorization: Bearer <token>` or `?token=<token>`. Only the folders given at the
//! start can be seen, and nothing can be deleted unless `--allow-delete` is used, which requires
//! a token.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use axum::extract::{Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use spacegrove::csv::{self, Export};
use spacegrove::filter::Filter;
use spacegrove::ops;
use spacegrove::scan::{self, Options, Progress, Scan};
use spacegrove::tree::{
    attr, Id, Tree, DELETED, HARDLINK, LINK, MOUNT, NONE, ROOT, SHARED, UNREADABLE,
};
use spacegrove::treemap::{self, Colors};
use spacegrove::view::{self, DupBy, Order, Sort, TypeStat, Units};
use spacegrove::volumes::{self, Volume};

const PAGE: &str = include_str!("../assets/index.html");

#[derive(clap::Args)]
pub struct WebArgs {
    /// Folders or drives that can be scanned and seen. All the drives when there is none.
    paths: Vec<PathBuf>,
    /// Address to listen on. Use 0.0.0.0:8087 to reach it from other machines.
    #[arg(long, default_value = "127.0.0.1:8087")]
    bind: String,
    /// Password for the data; also read from SPACEGROVE_TOKEN.
    #[arg(long, env = "SPACEGROVE_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Let the page delete files. Needs a token.
    #[arg(long)]
    allow_delete: bool,
}

struct Loaded {
    tree: Tree,
    root: PathBuf,
    types: Vec<TypeStat>,
    colors: Colors,
    info: Value,
}

struct App {
    opts: Options,
    roots: Vec<PathBuf>,
    token: Option<String>,
    allow_delete: bool,
    data: RwLock<Option<Loaded>>,
    /// The scan in progress, if any.
    running: Mutex<Option<Arc<Progress>>>,
    error: Mutex<Option<String>>,
    /// Changes with each scan and deletion: node ids belong to one version.
    version: std::sync::atomic::AtomicU64,
}

type Shared = Arc<App>;
type Answer = Result<Response, (StatusCode, String)>;

pub fn run(opts: Options, _units: Units, a: WebArgs) -> Result<()> {
    let token = a.token.filter(|t| !t.is_empty());
    anyhow::ensure!(
        !a.allow_delete || token.is_some(),
        "--allow-delete needs --token (or SPACEGROVE_TOKEN)"
    );
    let roots: Vec<PathBuf> = if a.paths.is_empty() {
        volumes::list().into_iter().map(|v| v.mount).collect()
    } else {
        a.paths.iter().map(|p| scan::absolute(p)).collect()
    };
    anyhow::ensure!(!roots.is_empty(), "nothing to scan");
    let app = Arc::new(App {
        opts,
        roots,
        token,
        allow_delete: a.allow_delete,
        data: RwLock::new(None),
        running: Mutex::new(None),
        error: Mutex::new(None),
        version: 0.into(),
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(serve(app, a.bind))
}

fn router(app: Shared) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/scan", post(start))
        .route("/api/cancel", post(cancel))
        .route("/api/children", get(children))
        .route("/api/files", get(files))
        .route("/api/types", get(types))
        .route("/api/dups", get(dups))
        .route("/api/treemap", get(map))
        .route("/api/treemap.png", get(map_png))
        .route("/api/export.csv", get(export))
        .route("/api/delete", post(delete))
        .route("/metrics", get(metrics))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        // The page has no data; it asks for the token itself.
        .route("/", get(page))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(app)
}

async fn serve(app: Shared, bind: String) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let local = listener.local_addr()?;
    eprintln!("spacegrove web on http://{local}");
    if app.token.is_none() && !local.ip().is_loopback() {
        eprintln!(
            "warning: listening beyond localhost without --token; anyone on the network can see \
             the file names"
        );
    }
    // The first folder is ready when the page opens.
    begin(&app, app.roots[0].clone());
    axum::serve(listener, router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn page() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
                 img-src 'self' blob: data:; connect-src 'self'; base-uri 'none'; \
                 form-action 'none'; frame-ancestors 'none'",
            ),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(PAGE),
    )
}

/// Constant-time comparison, so the token cannot be guessed byte by byte from timings.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |x, (a, b)| x | (a ^ b)) == 0
}

#[derive(Deserialize)]
struct Token {
    token: Option<String>,
}

async fn auth(
    State(s): State<Shared>,
    Query(q): Query<Token>,
    req: Request,
    next: Next,
) -> Response {
    let h = req.headers();
    if let Some(expected) = &s.token {
        let given = h
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .or(q.token.as_deref());
        if !given.is_some_and(|g| same(g, expected)) {
            return (StatusCode::UNAUTHORIZED, "token required").into_response();
        }
    } else {
        // Without a token, only the machine itself: a name that is not an address or localhost
        // means that another site made the browser come here (DNS rebinding).
        let host = h
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let name = host.rsplit_once(':').map_or(host, |(n, p)| {
            if p.bytes().all(|b| b.is_ascii_digit()) {
                n
            } else {
                host
            }
        });
        let ip = name.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
        if ip.is_err() && name != "localhost" {
            let m = "use the IP address, or start with --token";
            return (StatusCode::FORBIDDEN, m).into_response();
        }
    }
    // Other sites can send simple POST requests, but not with this header.
    if req.method() != axum::http::Method::GET && !h.contains_key("x-spacegrove") {
        return (StatusCode::FORBIDDEN, "missing X-SpaceGrove header").into_response();
    }
    next.run(req).await
}

fn begin(app: &Shared, root: PathBuf) -> bool {
    let progress = Arc::new(Progress::default());
    {
        let mut r = app.running.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_some() {
            return false;
        }
        *r = Some(progress.clone());
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let r = scan::scan(std::slice::from_ref(&root), &app.opts, &progress);
        let mut error = None;
        match r {
            Ok(s) => {
                let info = info(&s);
                let types = view::types(&s.tree);
                let l = Loaded {
                    colors: Colors::new(&types),
                    types,
                    tree: s.tree,
                    root,
                    info,
                };
                *app.data.write().unwrap_or_else(|e| e.into_inner()) = Some(l);
                app.version.fetch_add(1, Relaxed);
            }
            Err(e) => error = Some(format!("{e:#}")),
        }
        *app.error.lock().unwrap_or_else(|e| e.into_inner()) = error;
        *app.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
    });
    true
}

fn info(s: &Scan) -> Value {
    json!({
        "seconds": s.elapsed.as_secs_f64(),
        "methods": s.methods,
        "notes": s.notes,
        "unreadable": s.tree.extra.unreadable,
        "when": chrono::Local::now().to_rfc3339(),
    })
}

/// Runs something heavy with the tree, off the threads that answer requests.
async fn with_tree(s: Shared, f: impl FnOnce(&Loaded) -> Answer + Send + 'static) -> Answer {
    tokio::task::spawn_blocking(move || {
        let d = s.data.read().unwrap_or_else(|e| e.into_inner());
        match &*d {
            Some(l) => f(l),
            None => Err((StatusCode::CONFLICT, "nothing scanned yet".into())),
        }
    })
    .await
    .unwrap_or_else(|_| Err((StatusCode::INTERNAL_SERVER_ERROR, "failed".into())))
}

fn item(t: &Tree, i: Id, path: bool) -> Value {
    let n = t.node(i);
    let mut flags = String::new();
    for (f, c) in [
        (HARDLINK, 'h'),
        (LINK, 'l'),
        (MOUNT, 'm'),
        (UNREADABLE, 'x'),
        (SHARED, 's'),
    ] {
        if n.has(f) {
            flags.push(c);
        }
    }
    let mut v = json!({
        "id": i,
        "name": if i == ROOT { t.path(i) } else { t.name(i).into_owned() },
        "dir": n.is_dir(),
        "size": n.size,
        "alloc": n.alloc,
        "time": csv::date(n.mtime, false),
        "attr": attr::letters(n.attrs),
        "files": n.files,
        "folders": n.folders,
        "open": !t.children(i).is_empty(),
        "flags": flags,
        "percent": csv::percent(t, i),
    });
    if path {
        v["path"] = t.path(i).into();
    }
    v
}

fn valid(t: &Tree, id: Id) -> Result<Id, (StatusCode, String)> {
    match t.get(id) {
        Some(n) if !n.has(DELETED) => Ok(id),
        _ => Err((StatusCode::NOT_FOUND, "no such item; scan again".into())),
    }
}

fn describe(v: &Volume) -> Value {
    json!({
        "mount": v.mount, "fs": v.fs, "label": v.label,
        "total": v.total, "used": v.used, "free": v.free,
    })
}

async fn status(State(s): State<Shared>) -> Json<Value> {
    let running = s.running.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let progress = running.map(|p| {
        json!({
            "files": p.files.load(Relaxed), "folders": p.folders.load(Relaxed),
            "bytes": p.bytes.load(Relaxed), "fraction": p.fraction(),
        })
    });
    // While a scan is being stored the lock is taken for a moment; do not wait for it here.
    let scanned = s.data.try_read().ok().and_then(|d| {
        d.as_ref()
            .map(|l| json!({ "root": item(&l.tree, ROOT, true), "info": l.info }))
    });
    let roots: Vec<Value> = s
        .roots
        .iter()
        .map(|r| json!({ "path": r, "volume": volumes::of(r).as_ref().map(describe) }))
        .collect();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "data": s.version.load(Relaxed),
        "privileged": volumes::privileged(),
        "allow_delete": s.allow_delete,
        "roots": roots,
        "running": progress,
        "scanned": scanned,
        "error": *s.error.lock().unwrap_or_else(|e| e.into_inner()),
    }))
}

#[derive(Deserialize)]
struct ScanBody {
    path: String,
}

async fn start(State(s): State<Shared>, Json(b): Json<ScanBody>) -> Answer {
    let p = scan::absolute(Path::new(&b.path));
    if !s.roots.iter().any(|r| p.starts_with(r)) {
        let m = "that folder is outside the ones given to `spacegrove web`";
        return Err((StatusCode::FORBIDDEN, m.into()));
    }
    if begin(&s, p) {
        Ok(StatusCode::ACCEPTED.into_response())
    } else {
        Err((StatusCode::CONFLICT, "a scan is already running".into()))
    }
}

async fn cancel(State(s): State<Shared>) -> StatusCode {
    if let Some(p) = &*s.running.lock().unwrap_or_else(|e| e.into_inner()) {
        p.cancel.store(true, Relaxed);
    }
    StatusCode::ACCEPTED
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    id: Id,
    #[serde(default)]
    sort: Sort,
    #[serde(default)]
    reverse: bool,
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

async fn children(State(s): State<Shared>, Query(q): Query<ListQuery>) -> Answer {
    with_tree(s, move |l| {
        let id = valid(&l.tree, q.id)?;
        let v = view::children(&l.tree, id, q.sort, q.reverse);
        let page: Vec<Value> = v
            .iter()
            .skip(q.offset)
            .take(q.limit.unwrap_or(500).min(5000))
            .map(|&i| item(&l.tree, i, false))
            .collect();
        Ok(Json(json!({ "total": v.len(), "items": page })).into_response())
    })
    .await
}

async fn files(State(s): State<Shared>, Query(q): Query<ListQuery>) -> Answer {
    with_tree(s, move |l| {
        let f = Filter::new(&q.q).map_err(|e| (StatusCode::BAD_REQUEST, format!("{e:#}")))?;
        let t = &l.tree;
        let limit = q.limit.unwrap_or(500).min(5000);
        let simple = f.is_empty() && q.sort == Sort::Allocated && !q.reverse;
        let (total, v) = if simple {
            (t.root().files as usize, view::largest(t, q.offset + limit))
        } else {
            let mut v = f.select(t);
            if f.is_empty() {
                v.retain(|&i| !t.node(i).is_dir());
            }
            q.sort.apply(t, &mut v);
            if q.reverse {
                v.reverse();
            }
            (v.len(), v)
        };
        let page: Vec<Value> = v
            .iter()
            .skip(q.offset)
            .take(limit)
            .map(|&i| item(t, i, true))
            .collect();
        Ok(Json(json!({ "total": total, "items": page })).into_response())
    })
    .await
}

fn hex([r, g, b]: treemap::Rgb) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

async fn types(State(s): State<Shared>) -> Answer {
    with_tree(s, |l| {
        let total = l.tree.root().alloc.max(1) as f64;
        let v: Vec<Value> = l
            .types
            .iter()
            .take(1000)
            .map(|x| {
                json!({
                    "ext": x.ext, "query": view::type_query(&x.ext), "files": x.files, "size": x.size, "alloc": x.alloc,
                    "percent": x.alloc as f64 * 100.0 / total,
                    "color": hex(l.colors.of_ext(&x.ext)),
                })
            })
            .collect();
        Ok(Json(v).into_response())
    })
    .await
}

#[derive(Deserialize)]
struct DupQuery {
    #[serde(default)]
    by: DupBy,
}

async fn dups(State(s): State<Shared>, Query(q): Query<DupQuery>) -> Answer {
    with_tree(s, move |l| {
        let v = view::duplicates(&l.tree, q.by, 1 << 20, &|| false);
        let waste: u64 = v.iter().map(|d| d.waste).sum();
        let groups: Vec<Value> = v
            .iter()
            .take(500)
            .map(|d| {
                let items: Vec<Value> = d.ids.iter().map(|&i| item(&l.tree, i, true)).collect();
                json!({ "waste": d.waste, "items": items })
            })
            .collect();
        Ok(Json(json!({ "total": v.len(), "waste": waste, "groups": groups })).into_response())
    })
    .await
}

#[derive(Deserialize)]
struct MapQuery {
    #[serde(default)]
    id: Id,
    w: u32,
    h: u32,
    /// Room for folder names, in pixels.
    #[serde(default)]
    header: f32,
    #[serde(default)]
    logical: bool,
}

fn cells(l: &Loaded, q: &MapQuery) -> Result<Vec<treemap::Cell>, (StatusCode, String)> {
    if !(16..=8192).contains(&q.w) || !(16..=8192).contains(&q.h) {
        return Err((StatusCode::BAD_REQUEST, "between 16 and 8192 pixels".into()));
    }
    let o = treemap::Options {
        allocated: !q.logical,
        header: q.header.clamp(0.0, 100.0),
        ..Default::default()
    };
    let id = valid(&l.tree, q.id)?;
    Ok(treemap::layout(&l.tree, id, q.w as f32, q.h as f32, &o))
}

/// The cells big enough to point at: `[id, x, y, w, h, depth, leaf, name, size]`.
async fn map(State(s): State<Shared>, Query(q): Query<MapQuery>) -> Answer {
    with_tree(s, move |l| {
        let t = &l.tree;
        let v: Vec<Value> = cells(l, &q)?
            .iter()
            .filter(|c| c.id != NONE && c.w * c.h >= 24.0)
            .map(|c| {
                let r = |v: f32| (v * 10.0).round() / 10.0;
                json!([
                    c.id,
                    r(c.x),
                    r(c.y),
                    r(c.w),
                    r(c.h),
                    c.depth,
                    c.leaf,
                    t.name(c.id),
                    t.node(c.id).alloc
                ])
            })
            .collect();
        let mut chain = Vec::new();
        let mut at = q.id;
        while at != NONE {
            let name = if at == ROOT {
                t.path(at)
            } else {
                t.name(at).into_owned()
            };
            chain.push(json!({ "id": at, "name": name }));
            at = t.node(at).parent;
        }
        chain.reverse();
        Ok(Json(json!({ "cells": v, "path": chain })).into_response())
    })
    .await
}

async fn map_png(State(s): State<Shared>, Query(q): Query<MapQuery>) -> Answer {
    with_tree(s, move |l| {
        let cells = cells(l, &q)?;
        let size = (q.w as usize, q.h as usize);
        let img = treemap::render(&l.tree, &cells, &l.colors, size, treemap::FOLDER, false);
        let png = treemap::png(&img, size.0, size.1)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(([(header::CONTENT_TYPE, "image/png")], png).into_response())
    })
    .await
}

async fn export(State(s): State<Shared>, Query(q): Query<ListQuery>) -> Answer {
    with_tree(s, move |l| {
        let o = Export {
            filter: Filter::new(&q.q).map_err(|e| (StatusCode::BAD_REQUEST, format!("{e:#}")))?,
            ..Default::default()
        };
        let mut out = Vec::new();
        csv::export(&l.tree, valid(&l.tree, q.id)?, &o, &mut out)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let h = [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"spacegrove.csv\"",
            ),
        ];
        Ok((h, out).into_response())
    })
    .await
}

#[derive(Deserialize)]
struct DeleteBody {
    id: Id,
    /// The path the person saw: ids change with each scan, and this must match.
    path: String,
}

async fn delete(State(s): State<Shared>, Json(b): Json<DeleteBody>) -> Answer {
    if !s.allow_delete {
        let m = "start with --allow-delete to delete from the page";
        return Err((StatusCode::FORBIDDEN, m.into()));
    }
    tokio::task::spawn_blocking(move || {
        let mut d = s.data.write().unwrap_or_else(|e| e.into_inner());
        let Some(l) = d.as_mut() else {
            return Err((StatusCode::CONFLICT, "nothing scanned yet".into()));
        };
        let id = valid(&l.tree, b.id)?;
        if id == ROOT || l.tree.path(id) != b.path {
            return Err((StatusCode::CONFLICT, "the list has changed; reload".into()));
        }
        ops::delete(&l.tree.os_path(id))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
        let before = l.tree.root().alloc;
        l.tree.remove(id);
        l.types = view::types(&l.tree);
        s.version.fetch_add(1, Relaxed);
        let freed = before - l.tree.root().alloc;
        Ok(Json(json!({ "freed": freed })).into_response())
    })
    .await
    .unwrap_or_else(|_| Err((StatusCode::INTERNAL_SERVER_ERROR, "failed".into())))
}

/// Prometheus text format: the volumes, and the first level of the last scan.
async fn metrics(State(s): State<Shared>) -> Response {
    let q = |v: &str| {
        v.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', " ")
    };
    let mut out = String::new();
    for (name, help) in [
        ("total", "Size of the volume"),
        ("used", "Used space"),
        ("free", "Free space"),
    ] {
        out.push_str(&format!(
            "# HELP spacegrove_volume_{name}_bytes {help}\n# TYPE spacegrove_volume_{name}_bytes gauge\n"
        ));
        for v in volumes::list() {
            let n = match name {
                "total" => v.total,
                "used" => v.used,
                _ => v.free,
            };
            let mount = q(&v.mount.to_string_lossy());
            out.push_str(&format!(
                "spacegrove_volume_{name}_bytes{{mount=\"{mount}\"}} {n}\n"
            ));
        }
    }
    if let Some(l) = &*s.data.read().unwrap_or_else(|e| e.into_inner()) {
        out.push_str(
            "# HELP spacegrove_folder_bytes Space on disk by folder, first level\n\
             # TYPE spacegrove_folder_bytes gauge\n",
        );
        let root = q(&l.root.to_string_lossy());
        for i in view::children(&l.tree, ROOT, Sort::Allocated, false) {
            let n = l.tree.node(i);
            if n.is_dir() {
                out.push_str(&format!(
                    "spacegrove_folder_bytes{{root=\"{root}\",folder=\"{}\"}} {}\n",
                    q(&l.tree.name(i)),
                    n.alloc
                ));
            }
        }
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn app(token: Option<&str>, allow_delete: bool, root: PathBuf) -> Shared {
        let s = scan::scan(
            std::slice::from_ref(&root),
            &Options::default(),
            &Progress::default(),
        )
        .unwrap();
        let types = view::types(&s.tree);
        Arc::new(App {
            opts: Options::default(),
            roots: vec![root.clone()],
            token: token.map(Into::into),
            allow_delete,
            running: Mutex::new(None),
            error: Mutex::new(None),
            version: 1.into(),
            data: RwLock::new(Some(Loaded {
                info: info(&s),
                colors: Colors::new(&types),
                types,
                tree: s.tree,
                root,
            })),
        })
    }

    async fn ask(addr: std::net::SocketAddr, req: &str, extra: &str, body: &str) -> String {
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let host = if extra.contains("Host:") {
            ""
        } else {
            "Host: 127.0.0.1\r\n"
        };
        let msg = format!(
            "{req} HTTP/1.1\r\n{host}Connection: close\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n{extra}\r\n{body}",
            body.len()
        );
        c.write_all(msg.as_bytes()).await.unwrap();
        let mut v = Vec::new();
        c.read_to_end(&mut v).await.unwrap();
        String::from_utf8_lossy(&v).into_owned()
    }

    #[tokio::test]
    async fn api_and_its_limits() {
        let dir = std::env::temp_dir().join(format!("spacegrove-web-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a.bin"), vec![1u8; 50_000]).unwrap();
        std::fs::write(dir.join("b.txt"), vec![1u8; 9_000]).unwrap();
        let root = scan::absolute(&dir);

        let serve = |a: Shared| async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(l, router(a)).await });
            addr
        };
        let open = serve(app(None, false, root.clone())).await;
        let s = ask(open, "GET /api/children", "", "").await;
        assert!(s.contains("\"sub\"") && s.contains("\"b.txt\""), "{s}");
        assert!(ask(open, "GET /api/files?q=*.bin", "", "")
            .await
            .contains("a.bin"));
        assert!(ask(open, "GET /api/files?q=re:(", "", "")
            .await
            .contains("400"));
        assert!(ask(open, "GET /api/treemap?w=300&h=200", "", "")
            .await
            .contains("cells"));
        assert!(ask(open, "GET /api/treemap.png?w=99999&h=9", "", "")
            .await
            .contains("400"));
        assert!(ask(open, "GET /api/children?id=999", "", "")
            .await
            .contains("404"));
        assert!(ask(open, "GET /metrics", "", "")
            .await
            .contains("spacegrove_folder_bytes"));
        assert!(ask(open, "GET /", "", "").await.contains("SpaceGrove"));
        // Another site behind a rebound name, and a request from another site.
        let bad = ask(open, "GET /api/children", "Host: evil.example\r\n", "").await;
        assert!(bad.contains("403"));
        assert!(ask(open, "POST /api/cancel", "", "").await.contains("403"));
        let x = "X-SpaceGrove: 1\r\n";
        let up = json!({ "path": dir.parent() }).to_string();
        assert!(ask(open, "POST /api/scan", x, &up).await.contains("403"));
        assert!(ask(open, "POST /api/delete", x, "{\"id\":1,\"path\":\"\"}")
            .await
            .contains("403"));

        let a = app(Some("secret"), true, root);
        let (id, path) = {
            let d = a.data.read().unwrap();
            let t = &d.as_ref().unwrap().tree;
            let i = view::largest(t, 1)[0];
            (i, t.path(i))
        };
        let shut = serve(a).await;
        assert!(ask(shut, "GET /api/children", "", "").await.contains("401"));
        assert!(ask(shut, "GET /api/children?token=secreT", "", "")
            .await
            .contains("401"));
        assert!(ask(shut, "GET /api/children?token=secret", "", "")
            .await
            .contains("200 OK"));
        let h = "X-SpaceGrove: 1\r\nAuthorization: Bearer secret\r\n";
        let wrong = json!({ "id": id, "path": "/other" }).to_string();
        assert!(ask(shut, "POST /api/delete", h, &wrong)
            .await
            .contains("409"));
        assert!(dir.join("sub/a.bin").exists());
        let right = json!({ "id": id, "path": path }).to_string();
        assert!(ask(shut, "POST /api/delete", h, &right)
            .await
            .contains("freed"));
        assert!(!dir.join("sub/a.bin").exists() && dir.join("b.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
