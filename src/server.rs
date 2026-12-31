use kivo::{
    Analysis, ByteSpan, FileGrant, FileResolver, Options, Resolver, ResourceKind, Snapshot, Source,
    SymbolKind,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use url::Url;

const SOURCE_LIMIT: &str = "Source size limit exceeded; full document sync required";
#[derive(Default)]
pub struct Server {
    limits: kivo::Limits,
    documents: BTreeMap<String, OpenDocument>,
    roots: Vec<PathBuf>,
    resolver: Option<Arc<FileResolver>>,
    mode: Option<kivo::FormatMode>,
    initialized: bool,
    shutdown: bool,
}
// Authorise through the file resolver before substituting an open editor buffer.
struct WorkspaceResolver {
    files: Arc<FileResolver>,
    buffers: BTreeMap<String, Vec<u8>>,
    unavailable: BTreeSet<String>,
    roots: Vec<PathBuf>,
    dependencies: Arc<Mutex<BTreeSet<String>>>,
}
impl Resolver for WorkspaceResolver {
    fn resolve(&self, from: &str, path: &str, kind: ResourceKind) -> kivo::Result<Snapshot> {
        let path = if kind == ResourceKind::Import {
            kivo::import_path(path)
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        let path = path.as_ref();
        // Resolve a not-yet-saved buffer only through its existing canonical parent.
        // Existing files, including symlinks, always go through FileResolver.
        let candidate = workspace_candidate(from, path).filter(|p| {
            matches!(kind, ResourceKind::Import | ResourceKind::Schema)
                && self.roots.iter().any(|root| p.starts_with(root))
        });
        if let Some(path) = &candidate {
            self.dependencies
                .lock()
                .expect("dependency lock")
                .insert(path.to_string_lossy().into_owned());
        }
        let snapshot = self.files.resolve(from, path, kind);
        let mut snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let Some(path) = candidate else {
                    return Err(error);
                };
                if !std::fs::symlink_metadata(&path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return Err(error);
                }
                let identity = path.to_string_lossy().into_owned();
                let Some(content) = self.buffers.get(&identity) else {
                    return Err(error);
                };
                Snapshot {
                    identity,
                    content: content.clone(),
                }
            }
        };
        self.dependencies
            .lock()
            .expect("dependency lock")
            .insert(snapshot.identity.clone());
        if self.unavailable.contains(&snapshot.identity) {
            return Err(kivo::Error(vec![kivo::Diagnostic {
                code: "KIVO_RESOURCE".into(),
                phase: "resolve".into(),
                path: vec![],
                message: "Open document is out of sync or exceeds the source limit".into(),
                source: None,
                span: None,
                constraint: None,
                source_format: None,
                target_format: None,
            }]));
        }
        if let Some(content) = self.buffers.get(&snapshot.identity) {
            snapshot.content.clone_from(content);
        }
        Ok(snapshot)
    }
}
struct OpenDocument {
    text: String,
    version: i64,
    source: Option<Source>,
    analysis: Option<Analysis>,
    dependencies: BTreeSet<String>,
    sync_error: Option<&'static str>,
}
#[derive(Clone)]
struct Location {
    uri: String,
    span: ByteSpan,
}
fn file_path(uri: &str) -> Option<PathBuf> {
    Url::parse(uri).ok()?.to_file_path().ok()
}
fn file_uri(path: &Path) -> Option<String> {
    #[cfg(windows)]
    let path = {
        // canonicalize() returns extended-length Windows paths. Emit ordinary
        // file URIs so editors recognise the same document in the workspace.
        let raw = path.to_str()?;
        let normal = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else {
            raw.strip_prefix(r"\\?\").unwrap_or(raw).to_owned()
        };
        PathBuf::from(normal)
    };
    #[cfg(windows)]
    let path = path.as_path();
    Some(Url::from_file_path(path).ok()?.to_string())
}
// The final component may be a new file. Canonicalize the parent before
// comparing against workspace grants, and never follow a missing final symlink.
fn workspace_candidate(from: &str, path: &str) -> Option<PathBuf> {
    if path.is_empty() || path.contains("://") {
        return None;
    }
    let path = Path::new(path);
    let full = if path.is_absolute() {
        path.to_owned()
    } else {
        let base = Path::new(from);
        if !base.is_absolute() {
            return None;
        }
        base.parent()?.join(path)
    };
    let name = full.file_name()?;
    let parent = full.parent()?.canonicalize().ok()?;
    Some(parent.join(name))
}
fn identity(uri: &str) -> String {
    file_path(uri)
        .map(|p| {
            p.canonicalize()
                .ok()
                .or_else(|| workspace_candidate("", p.to_str()?))
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| uri.into())
}

// LSP positions count UTF-16 code units. Reject positions inside surrogate pairs.
fn offset(text: &str, position: &Value) -> Option<usize> {
    let line = usize::try_from(position.get("line")?.as_u64()?).ok()?;
    let character = usize::try_from(position.get("character")?.as_u64()?).ok()?;
    let mut start = 0;
    for _ in 0..line {
        let next = text.get(start..)?.find('\n')?;
        start += next + 1;
    }
    let tail = text.get(start..)?;
    let line_text = tail.split('\n').next().unwrap_or("").trim_end_matches('\r');
    let mut units = 0;
    for (i, c) in line_text.char_indices() {
        if units == character {
            return Some(start + i);
        }
        units += c.len_utf16();
        if units > character {
            return None;
        }
    }
    (units == character).then_some(start + line_text.len())
}
fn position(text: &str, byte: usize) -> Value {
    let mut end = byte.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    let line = before.bytes().filter(|b| *b == b'\n').count();
    let column = before
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .encode_utf16()
        .count();
    json!({"line":line,"character":column})
}
fn range(text: &str, span: ByteSpan) -> Value {
    json!({"start":position(text,span.start),"end":position(text,span.end)})
}
fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}
fn kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Definition => "definition",
        SymbolKind::Property => "property",
        SymbolKind::Attribute => "attribute",
        SymbolKind::Namespace => "namespace",
        SymbolKind::Import => "imported definition",
        SymbolKind::ImportAlias => "import alias",
    }
}
fn symbol_kind(kind: SymbolKind) -> u32 {
    match kind {
        SymbolKind::Definition => 13,
        SymbolKind::Property => 7,
        SymbolKind::Attribute => 7,
        SymbolKind::Namespace => 3,
        SymbolKind::Import | SymbolKind::ImportAlias => 2,
    }
}
impl Server {
    pub fn is_shutdown(&self) -> bool {
        self.shutdown
    }
    fn workspace_resolver(
        &self,
        dependencies: Arc<Mutex<BTreeSet<String>>>,
        current: Option<(&str, &str)>,
    ) -> Option<Arc<dyn Resolver>> {
        let files = self.resolver.clone()?;
        let mut buffers = BTreeMap::new();
        let mut unavailable = BTreeSet::new();
        for (uri, doc) in &self.documents {
            if file_path(uri).is_some() {
                if doc.sync_error.is_some() {
                    unavailable.insert(identity(uri));
                } else {
                    buffers.insert(identity(uri), doc.text.as_bytes().to_vec());
                }
            }
        }
        if let Some((uri, text)) = current {
            if file_path(uri).is_some() {
                let id = identity(uri);
                unavailable.remove(&id);
                buffers.insert(id, text.as_bytes().to_vec());
            }
        }
        Some(Arc::new(WorkspaceResolver {
            files,
            buffers,
            unavailable,
            roots: self.roots.clone(),
            dependencies,
        }))
    }
    fn options(
        &self,
        uri: &str,
        text: &str,
        dependencies: Arc<Mutex<BTreeSet<String>>>,
    ) -> Options {
        Options {
            identity: identity(uri),
            resolver: self.workspace_resolver(dependencies, Some((uri, text))),
            ..Default::default()
        }
    }
    fn configure_roots(&mut self, params: &Value) {
        let mut roots = BTreeSet::new();
        if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array) {
            for folder in folders {
                if let Some(path) = folder
                    .get("uri")
                    .and_then(Value::as_str)
                    .and_then(file_path)
                    .and_then(|p| p.canonicalize().ok())
                {
                    roots.insert(path);
                }
            }
        } else if let Some(path) = params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(file_path)
            .and_then(|p| p.canonicalize().ok())
        {
            roots.insert(path);
        }
        self.roots = roots.into_iter().filter(|p| p.is_dir()).collect();
        let grants = self.roots.iter().flat_map(|p| {
            [ResourceKind::Import, ResourceKind::Schema].map(|kind| FileGrant {
                kind,
                path: p.clone(),
            })
        });
        self.resolver = FileResolver::new(grants).ok().map(Arc::new);
    }
    fn analyse(&self, uri: &str, text: String, version: i64) -> (OpenDocument, Value) {
        let dependencies = Arc::new(Mutex::new(BTreeSet::new()));
        let parsed = if text.len() > self.limits.source_bytes {
            None
        } else {
            Some(kivo::parse_source(text.as_bytes()))
        };
        let mut diagnostics = Vec::new();
        let source = match parsed {
            None => {
                diagnostics.push(json!({"range":range(&text,ByteSpan{start:0,end:0}),"severity":1,"code":"KIVO_RESOURCE","source":"kivo","message":"Source size limit exceeded"}));
                None
            }
            Some(Err(e)) => {
                self.diagnostics(&text, uri, e, &mut diagnostics);
                None
            }
            Some(Ok(source)) => {
                match source.resolve(self.options(uri, &text, dependencies.clone())) {
                    Err(e) => self.diagnostics(&text, uri, e, &mut diagnostics),
                    Ok(doc) => {
                        if !doc.schemas.is_empty() {
                            if let Err(e) = kivo::validate(&doc, &[], "json-compatible") {
                                self.diagnostics(&text, uri, e, &mut diagnostics);
                            }
                        }
                    }
                }
                Some(source)
            }
        };
        let analysis = source.as_ref().map(Source::analysis);
        let notification = notification(
            "textDocument/publishDiagnostics",
            json!({"uri":uri,"version":version,"diagnostics":diagnostics}),
        );
        let dependencies = dependencies.lock().expect("dependency lock").clone();
        (
            OpenDocument {
                text,
                version,
                source,
                analysis,
                dependencies,
                sync_error: None,
            },
            notification,
        )
    }
    fn diagnostics(&self, text: &str, uri: &str, error: kivo::Error, out: &mut Vec<Value>) {
        for d in error.0 {
            let local = d
                .source
                .as_deref()
                .is_none_or(|s| s == "<input>" || s == identity(uri));
            let span = if local {
                d.span
                    .map(|s| ByteSpan {
                        start: s.start,
                        end: s.end,
                    })
                    .unwrap_or(ByteSpan { start: 0, end: 0 })
            } else {
                ByteSpan { start: 0, end: 0 }
            };
            let message = if local {
                d.message
            } else {
                format!("{}: {}", d.source.unwrap_or_default(), d.message)
            };
            out.push(json!({"range":range(text,span),"severity":1,"code":d.code,"source":"kivo","message":message}));
        }
    }
    fn update(&mut self, uri: String, text: String, version: i64) -> Value {
        let (doc, notification) = self.analyse(&uri, text, version);
        self.documents.insert(uri, doc);
        notification
    }
    fn refresh_dependents(&mut self, changed_uri: &str) -> Vec<Value> {
        // Walk the reverse graph to a fixed point before updating any document.
        let mut changed = BTreeSet::from([identity(changed_uri)]);
        let mut affected = BTreeSet::new();
        loop {
            let mut added = false;
            for (uri, doc) in &self.documents {
                if uri != changed_uri
                    && doc.sync_error.is_none()
                    && !affected.contains(uri)
                    && doc.dependencies.iter().any(|d| changed.contains(d))
                {
                    affected.insert(uri.clone());
                    changed.insert(identity(uri));
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        let docs: Vec<_> = affected
            .into_iter()
            .filter_map(|uri| {
                let doc = self.documents.get(&uri)?;
                Some((uri, doc.text.clone(), doc.version))
            })
            .collect();
        docs.into_iter()
            .map(|(uri, text, version)| self.update(uri, text, version))
            .collect()
    }
    fn invalidate(&mut self, uri: String, version: i64, reason: &'static str) -> Vec<Value> {
        self.documents.insert(
            uri.clone(),
            OpenDocument {
                text: String::new(),
                version,
                source: None,
                analysis: None,
                dependencies: BTreeSet::new(),
                sync_error: Some(reason),
            },
        );
        let mut messages = vec![notification(
            "textDocument/publishDiagnostics",
            json!({
            "uri":uri,"version":version,"diagnostics":[{"range":{"start":{"line":0,"character":0},
            "end":{"line":0,"character":0}},"severity":1,"source":"kivo","code":"KIVO_SYNC",
            "message":reason}]}),
        )];
        messages.extend(self.refresh_dependents(&uri));
        messages
    }
    fn oversized(&mut self, uri: String, version: i64, text: &str) -> Vec<Value> {
        let messages = self.invalidate(uri.clone(), version, SOURCE_LIMIT);
        // Keep a bounded shadow so incremental edits can bring the document
        // back into range without requiring a close and reopen.
        if text.len() <= kivo::Limits::maximum().source_bytes {
            if let Some(doc) = self.documents.get_mut(&uri) {
                doc.text = text.to_owned();
            }
        }
        messages
    }
    fn change(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params["textDocument"]["uri"].as_str().map(str::to_owned) else {
            return vec![];
        };
        let Some(version) = params["textDocument"]["version"].as_i64() else {
            return vec![];
        };
        let Some(doc) = self.documents.get(&uri) else {
            return vec![];
        };
        if version <= doc.version {
            return vec![];
        }
        let mut text = doc.text.clone();
        let mut synced = doc.sync_error.is_none()
            || (doc.sync_error == Some(SOURCE_LIMIT) && !doc.text.is_empty());
        let Some(changes) = params["contentChanges"].as_array() else {
            return vec![];
        };
        for change in changes {
            let Some(new_text) = change["text"].as_str() else {
                return self.invalidate(uri, version, "Invalid edit; full document sync required");
            };
            if let Some(r) = change.get("range") {
                if !synced {
                    return self.invalidate(uri, version, "Full document sync required");
                }
                let (Some(start), Some(end)) =
                    (offset(&text, &r["start"]), offset(&text, &r["end"]))
                else {
                    return self.invalidate(
                        uri,
                        version,
                        "Invalid UTF-16 edit range; full document sync required",
                    );
                };
                if start > end {
                    return self.invalidate(
                        uri,
                        version,
                        "Invalid edit range; full document sync required",
                    );
                }
                if text
                    .len()
                    .saturating_sub(end - start)
                    .saturating_add(new_text.len())
                    > kivo::Limits::maximum().source_bytes
                {
                    return self.invalidate(
                        uri,
                        version,
                        "Source size limit exceeded; full document sync required",
                    );
                }
                text.replace_range(start..end, new_text);
            } else {
                if new_text.len() > kivo::Limits::maximum().source_bytes {
                    return self.invalidate(
                        uri,
                        version,
                        "Source size limit exceeded; full document sync required",
                    );
                }
                text = new_text.into();
                synced = true;
            }
        }
        if !synced {
            return self.invalidate(uri, version, "Full document sync required");
        }
        if text.len() > self.limits.source_bytes {
            return self.oversized(uri, version, &text);
        }
        let mut messages = vec![self.update(uri.clone(), text, version)];
        messages.extend(self.refresh_dependents(&uri));
        messages
    }
    fn location(
        &self,
        uri: &str,
        analysis: &Analysis,
        target: usize,
        member: Option<&str>,
        depth: usize,
    ) -> Option<Location> {
        if depth > 16 {
            return None;
        }
        let symbol = analysis.symbols.get(target)?;
        if let Some(import) = &symbol.import {
            let name = import.name.as_deref().or(member)?;
            let snapshot = self
                .workspace_resolver(Arc::default(), None)?
                .resolve(&identity(uri), &import.path, ResourceKind::Import)
                .ok()?;
            let next_uri = self
                .documents
                .keys()
                .find(|u| identity(u) == snapshot.identity)
                .cloned()
                .or_else(|| file_uri(Path::new(&snapshot.identity)))?;
            let source = if let Some(doc) = self.documents.get(&next_uri) {
                doc.source.clone()?
            } else {
                kivo::parse_source(&snapshot.content).ok()?
            };
            let next = source.analysis();
            let id = next
                .symbols
                .iter()
                .position(|s| s.public && s.name == name)?;
            return self.location(&next_uri, &next, id, None, depth + 1);
        }
        Some(Location {
            uri: uri.into(),
            span: symbol.span,
        })
    }
    fn locate(&self, uri: &str, at: usize) -> Option<Location> {
        let analysis = self.documents.get(uri)?.analysis.as_ref()?;
        let occurrence = analysis.occurrence_at(at)?;
        self.location(
            uri,
            analysis,
            occurrence.target?,
            occurrence.member.as_deref(),
            0,
        )
    }
    fn location_json(&self, location: &Location) -> Option<Value> {
        let text = if let Some(doc) = self.documents.get(&location.uri) {
            doc.text.clone()
        } else {
            let path = file_path(&location.uri)?;
            let snapshot = self
                .resolver
                .as_ref()?
                .resolve("", path.to_str()?, ResourceKind::Import)
                .ok()?;
            String::from_utf8(snapshot.content).ok()?
        };
        Some(json!({"uri":location.uri,"range":range(&text,location.span)}))
    }
    fn completion(&self, doc: &OpenDocument, at: usize) -> Value {
        let before = &doc.text[..at];
        let repaired = if doc.analysis.is_none() {
            crate::recovery::recover(&doc.text, at)
        } else {
            None
        };
        let analysis = doc.analysis.as_ref().or(repaired.as_ref());
        let prefix: String = before
            .chars()
            .rev()
            .take_while(|c| Analysis::identifier_continue(*c))
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let stem = &before[..before.len() - prefix.len()];
        let mut items = BTreeMap::<String, u32>::new();
        if let Some(a) = analysis {
            let pos = at.min(doc.text.len());
            if stem.ends_with('.') || stem.ends_with(".@") {
                let attribute = stem.ends_with(".@");
                let end = stem.len() - if attribute { 2 } else { 1 };
                if end > 0 && stem.rfind('$').is_some_and(|dollar| dollar < end) {
                    if let Some(o) = a.occurrence_at(end - 1) {
                        if let Some(id) = o.target {
                            let members = if attribute {
                                a.attributes_of(id)
                            } else {
                                a.members_of(id)
                            };
                            for member in members {
                                let s = &a.symbols[member];
                                if attribute || s.kind == SymbolKind::Property {
                                    items.insert(s.name.clone(), 10);
                                }
                            }
                        }
                    }
                }
            } else {
                for id in a.visible(pos) {
                    let s = &a.symbols[id];
                    if !stem.ends_with('$')
                        || matches!(
                            s.kind,
                            SymbolKind::Definition | SymbolKind::Import | SymbolKind::ImportAlias
                        )
                    {
                        items.insert(
                            s.name.clone(),
                            if s.kind == SymbolKind::Namespace {
                                9
                            } else {
                                6
                            },
                        );
                    }
                }
                if !stem.ends_with('$') {
                    for id in a.members_at(pos) {
                        let s = &a.symbols[id];
                        items.insert(s.name.clone(), 10);
                    }
                }
            }
        }
        if !stem.ends_with(['$', '.', ':', '@']) {
            for word in [
                "define",
                "pub",
                "import",
                "namespace",
                "schema",
                "override",
                "true",
                "false",
                "null",
            ] {
                items.entry(word.into()).or_insert(14);
            }
        }
        let list: Vec<_> = items
            .into_iter()
            .filter(|(s, _)| s.starts_with(&prefix))
            .map(|(label, kind)| json!({"label":label,"kind":kind}))
            .collect();
        json!({"isIncomplete":false,"items":list})
    }
    fn references(&self, uri: &str, at: usize, include_declaration: bool) -> Value {
        let Some(target) = self.locate(uri, at) else {
            return json!([]);
        };
        let mut found = Vec::new();
        if include_declaration {
            if let Some(location) = self.location_json(&target) {
                found.push(location);
            }
        }
        for (doc_uri, doc) in &self.documents {
            let Some(analysis) = &doc.analysis else {
                continue;
            };
            let mut cache = BTreeMap::new();
            for occurrence in &analysis.occurrences {
                let Some(id) = occurrence.target else {
                    continue;
                };
                let key = (id, occurrence.member.clone());
                let location = cache.entry(key).or_insert_with(|| {
                    self.location(doc_uri, analysis, id, occurrence.member.as_deref(), 0)
                });
                if location
                    .as_ref()
                    .is_some_and(|l| l.uri == target.uri && l.span == target.span)
                {
                    found.push(json!({"uri":doc_uri,"range":range(&doc.text, occurrence.span)}));
                }
            }
        }
        json!(found)
    }
    fn symbols(&self, uri: &str) -> Value {
        let Some(doc) = self.documents.get(uri) else {
            return json!([]);
        };
        let Some(analysis) = &doc.analysis else {
            return json!([]);
        };
        let symbols: Vec<_> = analysis.symbols.iter().map(|s| {
            let mut v = json!({"name":s.name,"kind":symbol_kind(s.kind),"location":{"uri":uri,"range":range(&doc.text,s.span)}});
            if let Some(parent) = s.parent { v["containerName"] = json!(analysis.symbols[parent].name); }
            v
        }).collect();
        json!(symbols)
    }
    fn request(&self, method: &str, params: &Value) -> Result<Value, (i32, &'static str)> {
        if method == "workspace/symbol" {
            let query = params["query"].as_str().unwrap_or("").to_lowercase();
            let mut result = Vec::new();
            for uri in self.documents.keys() {
                if let Some(items) = self.symbols(uri).as_array() {
                    result.extend(
                        items
                            .iter()
                            .filter(|s| {
                                s["name"]
                                    .as_str()
                                    .is_some_and(|n| n.to_lowercase().contains(&query))
                            })
                            .cloned(),
                    );
                }
            }
            return Ok(json!(result));
        }
        if !matches!(
            method,
            "textDocument/definition"
                | "textDocument/references"
                | "textDocument/hover"
                | "textDocument/completion"
                | "textDocument/documentSymbol"
                | "textDocument/formatting"
        ) {
            return Err((-32601, "Method not found"));
        }
        let uri = params["textDocument"]["uri"]
            .as_str()
            .ok_or((-32602, "Missing document URI"))?;
        let doc = self
            .documents
            .get(uri)
            .ok_or((-32602, "Document is not open"))?;
        if doc.sync_error.is_some() {
            return Err((-32602, "Full document sync required"));
        }
        if method == "textDocument/documentSymbol" {
            return Ok(self.symbols(uri));
        }
        if method == "textDocument/formatting" {
            let formatted = kivo::format(
                doc.text.as_bytes(),
                self.mode.unwrap_or(kivo::FormatMode::Standard),
            )
            .map_err(|_| (-32602, "Document has syntax errors"))?;
            if formatted == doc.text {
                return Ok(json!([]));
            }
            return Ok(
                json!([{"range":range(&doc.text, ByteSpan{start:0,end:doc.text.len()}),"newText":formatted}]),
            );
        }
        let at =
            offset(&doc.text, &params["position"]).ok_or((-32602, "Invalid UTF-16 position"))?;
        match method {
            "textDocument/completion" => Ok(self.completion(doc, at)),
            "textDocument/definition" => Ok(self
                .locate(uri, at)
                .and_then(|l| self.location_json(&l))
                .unwrap_or(Value::Null)),
            "textDocument/references" => Ok(self.references(
                uri,
                at,
                params["context"]["includeDeclaration"]
                    .as_bool()
                    .unwrap_or(false),
            )),
            "textDocument/hover" => {
                let Some(a) = &doc.analysis else {
                    return Ok(Value::Null);
                };
                let Some(o) = a.occurrence_at(at) else {
                    return Ok(Value::Null);
                };
                let Some(s) = o.target.and_then(|id| a.symbols.get(id)) else {
                    return Ok(Value::Null);
                };
                let mut text = format!("Kivo {} {}", kind_name(s.kind), s.name);
                if let Some(import) = &s.import {
                    text.push_str(&format!(" from {}", import.path));
                }
                Ok(
                    json!({"contents":{"kind":"plaintext","value":text},"range":range(&doc.text,o.span)}),
                )
            }
            _ => unreachable!(),
        }
    }
    pub fn handle(&mut self, message: Value) -> (Vec<Value>, bool) {
        if message["method"] == "initialize" && !self.initialized {
            let config = &message["params"]["initializationOptions"]["limits"];
            if !config.is_null() {
                let parsed = (|| {
                    let mut values = serde_json::to_value(kivo::Limits::default()).ok()?;
                    for (key, value) in config.as_object()? {
                        values.as_object_mut()?.insert(key.clone(), value.clone());
                    }
                    let limits: kivo::Limits = serde_json::from_value(values).ok()?;
                    kivo::with_limits(limits, || Ok(())).ok()?;
                    Some(limits)
                })();
                let Some(limits) = parsed else {
                    return (
                        message
                            .get("id")
                            .cloned()
                            .map(|id| {
                                vec![failure(
                                    id,
                                    -32602,
                                    "Invalid or unsupported resource limits",
                                )]
                            })
                            .unwrap_or_default(),
                        false,
                    );
                };
                self.limits = limits;
            }
        }
        let limits = self.limits;
        kivo::with_limits(limits, || Ok(self.handle_inner(message)))
            .expect("validated server limits")
    }
    fn handle_inner(&mut self, message: Value) -> (Vec<Value>, bool) {
        let id = message.get("id").cloned();
        let Some(method) = message["method"].as_str() else {
            return (
                id.map(|id| vec![failure(id, -32600, "Invalid request")])
                    .unwrap_or_default(),
                false,
            );
        };
        let params = &message["params"];
        if method == "exit" {
            return (vec![], true);
        }
        if let Some(id) = id {
            if method == "initialize" && !self.initialized {
                self.configure_roots(params);
                self.mode = match params["initializationOptions"]["formatMode"].as_str() {
                    Some("Inline") | Some("inline") => Some(kivo::FormatMode::Inline),
                    Some("Compact") | Some("compact") => Some(kivo::FormatMode::Compact),
                    _ => Some(kivo::FormatMode::Standard),
                };
                self.initialized = true;
                return (
                    vec![response(
                        id,
                        json!({"capabilities":{
                    "positionEncoding":"utf-16",
                    "textDocumentSync":{"openClose":true,"change":2},
                    "completionProvider":{"triggerCharacters":["$",".",":","@"]},
                    "hoverProvider":true,"definitionProvider":true,"referencesProvider":true,
                    "documentSymbolProvider":true,"workspaceSymbolProvider":true,
                    "documentFormattingProvider":true
                },"serverInfo":{"name":"kivo-lsp","version":env!("CARGO_PKG_VERSION")}}),
                    )],
                    false,
                );
            }
            if !self.initialized {
                return (vec![failure(id, -32002, "Server not initialized")], false);
            }
            if self.shutdown {
                return (vec![failure(id, -32600, "Server is shutting down")], false);
            }
            if method == "shutdown" {
                self.shutdown = true;
                return (vec![response(id, Value::Null)], false);
            }
            let reply = match self.request(method, params) {
                Ok(result) => response(id, result),
                Err((code, msg)) => failure(id, code, msg),
            };
            return (vec![reply], false);
        }
        if !self.initialized || self.shutdown {
            return (vec![], false);
        }
        let messages = match method {
            "textDocument/didOpen" => {
                let d = &params["textDocument"];
                match (d["uri"].as_str(), d["text"].as_str(), d["version"].as_i64()) {
                    (Some(uri), Some(text), Some(version)) => {
                        if text.len() > self.limits.source_bytes {
                            return (self.oversized(uri.into(), version, text), false);
                        }
                        let mut messages = vec![self.update(uri.into(), text.into(), version)];
                        messages.extend(self.refresh_dependents(uri));
                        messages
                    }
                    _ => vec![],
                }
            }
            "textDocument/didChange" => self.change(params),
            "textDocument/didClose" => {
                if let Some(uri) = params["textDocument"]["uri"].as_str() {
                    self.documents.remove(uri);
                    let mut messages = vec![notification(
                        "textDocument/publishDiagnostics",
                        json!({"uri":uri,"diagnostics":[]}),
                    )];
                    messages.extend(self.refresh_dependents(uri));
                    messages
                } else {
                    vec![]
                }
            }
            "workspace/didChangeWatchedFiles" | "textDocument/didSave" => {
                let docs: Vec<_> = self
                    .documents
                    .iter()
                    .filter(|(_, doc)| doc.sync_error.is_none())
                    .map(|(uri, doc)| (uri.clone(), doc.text.clone(), doc.version))
                    .collect();
                docs.into_iter()
                    .map(|(uri, text, version)| self.update(uri, text, version))
                    .collect()
            }
            _ => vec![],
        };
        (messages, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn file_uris_omit_windows_extended_path_prefixes() {
        assert_eq!(
            file_uri(Path::new(r"\\?\C:\a b\x.kivo")).as_deref(),
            Some("file:///C:/a%20b/x.kivo")
        );
        assert_eq!(
            file_uri(Path::new(r"\\?\UNC\server\share\x.kivo")).as_deref(),
            Some("file://server/share/x.kivo")
        );
    }

    #[test]
    fn refresh_walks_indirect_dependencies_even_when_only_direct_edges_are_known() {
        let mut server = Server::default();
        for (uri, dependencies) in [
            ("untitled:a", BTreeSet::from(["untitled:b".to_owned()])),
            ("untitled:b", BTreeSet::from(["untitled:c".to_owned()])),
            ("untitled:c", BTreeSet::new()),
            ("untitled:other", BTreeSet::new()),
        ] {
            server.documents.insert(
                uri.into(),
                OpenDocument {
                    text: "x = 1".into(),
                    version: 1,
                    source: None,
                    analysis: None,
                    dependencies,
                    sync_error: None,
                },
            );
        }
        let messages = server.refresh_dependents("untitled:c");
        let refreshed: BTreeSet<_> = messages
            .iter()
            .filter_map(|m| m["params"]["uri"].as_str())
            .collect();
        assert_eq!(refreshed, BTreeSet::from(["untitled:a", "untitled:b"]));
    }
}
