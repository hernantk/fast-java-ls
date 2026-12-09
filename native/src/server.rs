//! The LSP loop: JSON-RPC over stdio, documents, background project loading, dispatch.

use crate::analysis::{Unit, World};
use crate::fast::{fx_map, fx_set, FxHashMap, FxHashSet};
use crate::features;
use crate::index::Index;
use crate::project::{cache_home, Project};
use crate::{syntax, text};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

pub enum Event {
    Msg(Value),
    Loaded(Box<Index>, Loaded),
    Eof,
}

pub struct Loaded {
    pub classpath_ok: bool,
    pub src_zip: Option<PathBuf>,
    pub lombok_config: bool,
}

pub fn read_message(r: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut len = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let l = line.trim_end();
        if l.is_empty() {
            if len.is_some() {
                break;
            }
            continue;
        }
        if let Some(v) = l.strip_prefix("Content-Length:") {
            len = v.trim().parse::<usize>().ok();
        }
    }
    let mut buf = vec![0u8; len.unwrap_or(0)];
    r.read_exact(&mut buf)?;
    Ok(Some(serde_json::from_slice(&buf).unwrap_or(Value::Null)))
}

fn write_message(v: &Value) {
    let body = serde_json::to_vec(v).unwrap_or_default();
    let mut frame = Vec::with_capacity(body.len() + 32);
    let _ = write!(frame, "Content-Length: {}\r\n\r\n", body.len());
    frame.extend_from_slice(&body);
    let out = io::stdout();
    let mut o = out.lock();
    let _ = o.write_all(&frame);
    let _ = o.flush();
}

pub struct Server {
    world: World,
    tx: Sender<Event>,
    root: Option<PathBuf>,
    root_prefix: Option<String>,
    snippets: bool,
    classpath_ok: bool,
    pending: FxHashMap<String, Instant>,
    /// Open document keys that have been modified via `didChange` since `didOpen`.
    dirty: FxHashSet<String>,
    shutdown: bool,
    loading: bool,
}

const DIAG_DELAY: Duration = Duration::from_millis(200);

pub fn run() {
    let (tx, rx) = mpsc::channel();
    let reader_tx = tx.clone();
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut r = BufReader::with_capacity(64 * 1024, stdin.lock());
        loop {
            match read_message(&mut r) {
                Ok(Some(v)) => {
                    if reader_tx.send(Event::Msg(v)).is_err() {
                        break;
                    }
                }
                _ => {
                    let _ = reader_tx.send(Event::Eof);
                    break;
                }
            }
        }
    });
    let mut s = Server {
        world: World::new(cache_home().join("native").join("sources")),
        tx,
        root: None,
        root_prefix: None,
        snippets: false,
        classpath_ok: false,
        pending: fx_map(),
        dirty: fx_set(),
        shutdown: false,
        loading: false,
    };
    s.main_loop(rx);
}

impl Server {
    fn main_loop(&mut self, rx: Receiver<Event>) {
        loop {
            let wait = self.pending.values().min().map(|t| t.saturating_duration_since(Instant::now())).unwrap_or(Duration::from_secs(3600));
            match rx.recv_timeout(wait) {
                Ok(Event::Msg(v)) => self.handle(v),
                Ok(Event::Loaded(ix, info)) => self.loaded(*ix, info),
                Ok(Event::Eof) => std::process::exit(if self.shutdown { 0 } else { 1 }),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if !self.pending.is_empty() {
                let now = Instant::now();
                let due: Vec<String> = self.pending.iter().filter(|(_, t)| **t <= now).map(|(k, _)| k.clone()).collect();
                for k in due {
                    self.pending.remove(&k);
                    self.publish(&k);
                }
            }
        }
    }

    fn handle(&mut self, v: Value) {
        let method = v["method"].as_str().unwrap_or("");
        if method.is_empty() {
            return; // a response to one of our requests
        }
        let id = v.get("id");
        let params = v.get("params").unwrap_or(&Value::Null);
        let t0 = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| self.dispatch(method, params)));
        let ms = t0.elapsed().as_millis();
        if ms > 50 {
            log!("{method} took {ms}ms");
        }
        let Some(id) = id else { return };
        let resp = match result {
            Ok(Ok(r)) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Ok(Err((code, msg))) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}}),
            Err(_) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": format!("internal error in {method}")}}),
        };
        write_message(&resp);
    }

    fn unit(&self, params: &Value) -> Option<Rc<Unit>> {
        let uri = params["textDocument"]["uri"].as_str()?;
        let path = text::uri_to_path(uri)?;
        self.world.docs.get(&text::key(&path)).cloned()
    }

    fn dispatch(&mut self, method: &str, p: &Value) -> Result<Value, (i32, String)> {
        let w = &self.world;
        let off = |u: &Unit| features::pos_offset(u, &p["position"]);
        Ok(match method {
            "initialize" => return Ok(self.initialize(p)),
            "initialized" | "$/cancelRequest" | "$/setTrace" | "workspace/didChangeConfiguration" | "textDocument/didSave" => Value::Null,
            "shutdown" => {
                self.shutdown = true;
                Value::Null
            }
            "exit" => std::process::exit(if self.shutdown { 0 } else { 1 }),
            "textDocument/didOpen" => {
                let d = &p["textDocument"];
                self.set_doc(d["uri"].as_str().unwrap_or(""), d["text"].as_str().unwrap_or("").to_string(), d["version"].as_i64().unwrap_or(0), Duration::ZERO, false);
                Value::Null
            }
            "textDocument/didChange" => {
                let Some(u) = self.unit(p) else { return Ok(Value::Null) };
                let mut t = u.text.clone();
                text::apply_changes(&mut t, p["contentChanges"].as_array().map(|a| a.as_slice()).unwrap_or(&[]));
                let uri = u.uri.clone();
                self.set_doc(&uri, t, p["textDocument"]["version"].as_i64().unwrap_or(0), DIAG_DELAY, true);
                Value::Null
            }
            "textDocument/didClose" => {
                if let Some(u) = self.unit(p) {
                    let key = text::key(&u.path);
                    self.world.docs.remove(&key);
                    self.pending.remove(&key);
                    let was_dirty = self.dirty.remove(&key);
                    if was_dirty {
                        self.world.invalidate_file(&u.path);
                        if self.world.ready && self.world.index.file_id_by_key(&key).is_some() {
                            self.world.index.update_source(&u.path, None);
                        }
                    } else if let Some(id) = self.world.index.file_id_by_key(&key) {
                        // Clean close: keep parsed unit & models warm in disk_units!
                        self.world.cache_disk_unit(id, u.clone());
                    }
                    write_message(&json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": u.uri, "diagnostics": []}}));
                }
                Value::Null
            }
            "workspace/didChangeWatchedFiles" => {
                let mut reload = false;
                if let Some(changes) = p["changes"].as_array() {
                    for ch in changes {
                        let Some(path) = ch["uri"].as_str().and_then(text::uri_to_path) else { continue };
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if name.ends_with(".java") && !self.world.docs.contains_key(&text::key(&path)) && self.world.ready {
                            self.world.invalidate_file(&path);
                            self.world.index.update_source(&path, None);
                            self.world.invalidate_file(&path);
                        } else if matches!(name.as_str(), "pom.xml" | "build.gradle" | "build.gradle.kts") {
                            reload = true;
                        }
                    }
                }
                if reload {
                    self.load();
                }
                Value::Null
            }
            "textDocument/completion" => match self.unit(p) {
                Some(u) => features::completion(w, &u, off(&u), self.snippets),
                None => Value::Null,
            },
            "textDocument/hover" => self.unit(p).map_or(Value::Null, |u| features::hover(w, &u, off(&u))),
            "textDocument/definition" | "textDocument/declaration" => self.unit(p).map_or(Value::Null, |u| features::definition(w, &u, off(&u))),
            "textDocument/references" => match self.unit(p) {
                Some(u) => {
                    let incl = p["context"]["includeDeclaration"].as_bool().unwrap_or(false);
                    features::references(w, &u, off(&u), incl).map_or(json!([]), |r| features::locations(&r))
                }
                None => Value::Null,
            },
            "textDocument/documentHighlight" => self.unit(p).map_or(Value::Null, |u| features::highlights(w, &u, off(&u))),
            "textDocument/prepareRename" => self.unit(p).map_or(Value::Null, |u| features::prepare_rename(w, &u, off(&u))),
            "textDocument/rename" => match self.unit(p) {
                Some(u) => features::rename(w, &u, off(&u), p["newName"].as_str().unwrap_or("")),
                None => Value::Null,
            },
            "textDocument/documentSymbol" => self.unit(p).map_or(Value::Null, |u| features::document_symbols(&u)),
            "workspace/symbol" => features::workspace_symbols(w, p["query"].as_str().unwrap_or("")),
            "textDocument/signatureHelp" => self.unit(p).map_or(Value::Null, |u| features::signature_help(w, &u, off(&u))),
            "textDocument/codeAction" => match self.unit(p) {
                Some(u) => Value::Array(features::code_actions(w, &u, p["context"]["diagnostics"].as_array().map(|a| a.as_slice()).unwrap_or(&[]), p["context"]["only"].as_array())),
                None => Value::Null,
            },
            m if m.starts_with("$/") => Value::Null,
            _ => return Err((-32601, format!("unsupported: {method}"))),
        })
    }

    fn initialize(&mut self, p: &Value) -> Value {
        self.snippets = p["capabilities"]["textDocument"]["completion"]["completionItem"]["snippetSupport"].as_bool().unwrap_or(true);
        self.root = p["rootUri"]
            .as_str()
            .and_then(text::uri_to_path)
            .or_else(|| p["rootPath"].as_str().map(PathBuf::from))
            .or_else(|| p["workspaceFolders"][0]["uri"].as_str().and_then(text::uri_to_path));
        self.root_prefix = self.root.as_ref().map(|r| format!("{}/", text::key(r)));
        self.load();
        json!({
            "capabilities": {
                "positionEncoding": "utf-16",
                "textDocumentSync": {"openClose": true, "change": 2, "save": {"includeText": false}},
                "completionProvider": {"triggerCharacters": [".", "@", ":"], "resolveProvider": false},
                "hoverProvider": true,
                "definitionProvider": true,
                "declarationProvider": true,
                "referencesProvider": true,
                "documentHighlightProvider": true,
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": true,
                "renameProvider": {"prepareProvider": true},
                "signatureHelpProvider": {"triggerCharacters": ["(", ","], "retriggerCharacters": [","]},
                "codeActionProvider": {"codeActionKinds": ["quickfix", "source.organizeImports"]},
            },
            "serverInfo": {"name": "fast-java-ls", "version": env!("CARGO_PKG_VERSION")}
        })
    }

    /// Loads the project (classpath, index) on a background thread.
    fn load(&mut self) {
        let Some(root) = self.root.clone() else { return };
        if self.loading {
            return;
        }
        self.loading = true;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            let mut project = Project::new(root);
            project.resolve_classpath();
            let (ix, lombok_config) = thread::scope(|s| {
                let root_ref = &project.root;
                let lc = s.spawn(move || crate::check::has_lombok_config(root_ref));
                let ix = Index::build(&project);
                (ix, lc.join().unwrap_or(false))
            });
            let ok = project.classpath_origin != "none" && project.jdk.as_ref().map_or(false, |j| j.ct_sym.is_some());
            log!("project ready in {}ms (release {}, classpath {})", t0.elapsed().as_millis(), project.release, project.classpath_origin);
            let info = Loaded { classpath_ok: ok, src_zip: project.jdk.as_ref().and_then(|j| j.src_zip.clone()), lombok_config };
            let _ = tx.send(Event::Loaded(Box::new(ix), info));
        });
    }

    fn loaded(&mut self, ix: Index, info: Loaded) {
        self.loading = false;
        self.world.index = ix;
        self.world.src_zip = info.src_zip;
        self.world.lombok_config = info.lombok_config;
        self.world.clear_models();
        self.world.ready = true;
        self.classpath_ok = info.classpath_ok;
        let docs: Vec<Rc<Unit>> = self.world.docs.values().cloned().collect();
        for u in &docs {
            if self.world.index.file_id(&u.path).is_some() {
                let declared = syntax::declared_types(u.root(), &u.text, &u.ctx.package).into_iter().map(|d| d.0).collect();
                self.world.index.update_source_declared(&u.path, &u.ctx.package, declared);
            }
        }
        let now = Instant::now();
        for u in docs {
            self.pending.insert(text::key(&u.path), now);
        }
    }

    fn set_doc(&mut self, uri: &str, t: String, version: i64, delay: Duration, is_change: bool) {
        let Some(path) = text::uri_to_path(uri) else { return };
        let key = text::key(&path);
        let mut need_invalidate = is_change;
        if !is_change {
            self.dirty.remove(&key);
            if let Some(id) = self.world.index.file_id_by_key(&key) {
                let t_hash = text::hash_u64_norm(&t);
                if let Some(cached) = self.world.cached_disk_unit(id) {
                    if cached.text == t {
                        if cached.version == version {
                            self.world.docs.insert(key.clone(), cached);
                            self.pending.insert(key, Instant::now() + delay);
                            return;
                        }
                    } else if text::hash_u64_norm(&cached.text) != t_hash {
                        need_invalidate = true;
                    }
                } else if self.world.has_model_for_file(&path) && !self.world.file_model_matches_hash(id, t_hash) {
                    need_invalidate = true;
                }
            }
        } else {
            self.dirty.insert(key.clone());
        }

        let unit = Rc::new(Unit::new(path.clone(), uri.to_string(), t, version));
        if need_invalidate {
            self.world.invalidate_file(&path);
        }
        if self.world.ready && path.extension().map_or(false, |x| x == "java") {
            let in_index = self.world.index.file_id_by_key(&key).is_some();
            if in_index || self.is_project_source_key(&key) {
                // Reuse the already-parsed tree — no second tree-sitter parse!
                let declared: Vec<String> = syntax::declared_types(unit.root(), &unit.text, &unit.ctx.package).into_iter().map(|d| d.0).collect();
                let changed = self.world.index.update_source_declared(&path, &unit.ctx.package, declared);
                if changed {
                    self.world.invalidate_file(&path);
                }
            }
        }
        self.world.docs.insert(key.clone(), unit);
        self.pending.insert(key, Instant::now() + delay);
    }

    fn is_project_source_key(&self, key: &str) -> bool {
        let Some(prefix) = &self.root_prefix else { return false };
        key.starts_with(prefix.as_str()) && key.contains("/src/")
    }

    fn publish(&mut self, key: &str) {
        if !self.world.ready {
            return; // everything would be red until the classpath is known; we come back once loaded
        }
        let Some(u) = self.world.docs.get(key).cloned() else { return };
        let t0 = Instant::now();
        let check = self.classpath_ok && self.world.index.file_id_by_key(key).is_some();
        let diags = catch_unwind(AssertUnwindSafe(|| features::diagnostics(&self.world, &u, check))).unwrap_or_default();
        let ms = t0.elapsed().as_millis();
        if ms > 50 {
            log!("diagnostics of {} took {ms}ms", u.path.display());
        }
        write_message(&json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": u.uri, "version": u.version, "diagnostics": diags}}));
    }
}
