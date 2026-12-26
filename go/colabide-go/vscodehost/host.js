// ColabIDE: host de extensiones de VS Code (subconjunto de la API).
// Lo lanza colabide-go (aislado con Landlock/seccomp). Habla JSON-RPC por stdin/stdout, una línea
// por mensaje. Lo que toca archivos va por las herramientas de ColabIDE (read_file, write_file,
// edit_file, list_files): el cambio llega en vivo a la sala y entra en la línea de tiempo.
'use strict';
const Module = require('module');
const path = require('path');
const fs = require('fs');
const readline = require('readline');

const out = process.stdout;
const log = (...a) => process.stderr.write('[vscode-host] ' + a.join(' ') + '\n');
// Una extensión que escribe en stdout rompería el protocolo: se manda al log.
console.log = console.info = console.debug = (...a) => log(...a.map(String));

let seq = 0;
const pending = new Map();
function send(msg) { out.write(JSON.stringify(msg) + '\n'); }
function call(method, params) {
  const id = 'h' + (++seq);
  send({ jsonrpc: '2.0', id, method, params });
  return new Promise((res, rej) => pending.set(id, { res, rej }));
}
function notify(method, params) { send({ jsonrpc: '2.0', method, params }); }

const ROOT = process.env.COLABIDE_PROJECT || process.cwd();
const STORAGE = process.env.COLABIDE_VSCODE_STORAGE || path.join(ROOT, '.colabide-vscode');
const unsupported = new Set();
function stub(name) {
  // Lo que no está implementado no rompe la extensión: devuelve algo que no hace nada.
  const f = function () {
    if (!unsupported.has(name)) { unsupported.add(name); notify('log', { text: 'API no soportada: ' + name }); }
    return disposable();
  };
  return new Proxy(f, { get: (t, p) => (p === 'then' ? undefined : stub(name + '.' + String(p))) });
}
function disposable(fn) { return { dispose: fn || (() => {}) }; }

// ---------------- tipos ----------------
class Position {
  constructor(line, character) { this.line = line; this.character = character; }
  isBefore(o) { return this.line < o.line || (this.line === o.line && this.character < o.character); }
  isEqual(o) { return this.line === o.line && this.character === o.character; }
  translate(dl = 0, dc = 0) { if (typeof dl === 'object') { dc = dl.characterDelta || 0; dl = dl.lineDelta || 0; } return new Position(this.line + dl, this.character + dc); }
  with(l, c) { return new Position(l ?? this.line, c ?? this.character); }
}
class Range {
  constructor(a, b, c, d) {
    if (typeof a === 'number') { a = new Position(a, b); b = new Position(c, d); }
    [this.start, this.end] = a.isBefore(b) || a.isEqual(b) ? [a, b] : [b, a];
  }
  get isEmpty() { return this.start.isEqual(this.end); }
  contains(p) { return !p.isBefore(this.start) && !this.end.isBefore(p); }
}
class Selection extends Range {
  constructor(a, b, c, d) { super(a, b, c, d); this.anchor = this.start; this.active = this.end; }
}
class Uri {
  constructor(scheme, p) { this.scheme = scheme; this.path = p; this.fsPath = p; this.authority = ''; this.query = ''; this.fragment = ''; }
  static file(p) { return new Uri('file', path.resolve(ROOT, p)); }
  static parse(s) { return s.startsWith('file://') ? new Uri('file', decodeURIComponent(s.slice(7))) : new Uri(s.split(':')[0], s.slice(s.indexOf(':') + 1)); }
  static joinPath(u, ...p) { return new Uri(u.scheme, path.join(u.path, ...p)); }
  with(c) { return new Uri(c.scheme || this.scheme, c.path || this.path); }
  toString() { return this.scheme + '://' + this.path; }
  toJSON() { return { scheme: this.scheme, path: this.path, fsPath: this.fsPath }; }
}
class EventEmitter {
  constructor() { this.l = []; this.event = (f, thisArg) => { const g = f.bind(thisArg); this.l.push(g); return disposable(() => (this.l = this.l.filter((x) => x !== g))); }; }
  fire(e) { for (const f of this.l) try { f(e); } catch (err) { log(err.stack); } }
  dispose() { this.l = []; }
}
class Disposable {
  constructor(fn) { this.fn = fn; }
  dispose() { this.fn && this.fn(); }
  static from(...d) { return new Disposable(() => d.forEach((x) => x && x.dispose && x.dispose())); }
}
class TextEdit {
  constructor(range, newText) { this.range = range; this.newText = newText; }
  static replace(r, t) { return new TextEdit(r, t); }
  static insert(p, t) { return new TextEdit(new Range(p, p), t); }
  static delete(r) { return new TextEdit(r, ''); }
}
class WorkspaceEdit {
  constructor() { this.edits = new Map(); this.creates = []; }
  _l(uri) { const k = uri.fsPath; if (!this.edits.has(k)) this.edits.set(k, []); return this.edits.get(k); }
  replace(uri, range, text) { this._l(uri).push(new TextEdit(range, text)); }
  insert(uri, pos, text) { this._l(uri).push(TextEdit.insert(pos, text)); }
  delete(uri, range) { this._l(uri).push(TextEdit.delete(range)); }
  set(uri, edits) { this.edits.set(uri.fsPath, [...edits]); }
  createFile(uri, opts) { this.creates.push([uri, opts || {}]); }
  get size() { return this.edits.size + this.creates.length; }
}
const enums = {
  StatusBarAlignment: { Left: 1, Right: 2 }, ViewColumn: { Active: -1, Beside: -2, One: 1, Two: 2 },
  DiagnosticSeverity: { Error: 0, Warning: 1, Information: 2, Hint: 3 }, ConfigurationTarget: { Global: 1, Workspace: 2, WorkspaceFolder: 3 },
  EndOfLine: { LF: 1, CRLF: 2 }, ProgressLocation: { SourceControl: 1, Window: 10, Notification: 15 },
  FileType: { Unknown: 0, File: 1, Directory: 2, SymbolicLink: 64 },
};
class ThemeColor { constructor(id) { this.id = id; } }
class ThemeIcon { constructor(id) { this.id = id; } }
class MarkdownString { constructor(v = '') { this.value = v; } appendText(t) { this.value += t; return this; } appendMarkdown(t) { this.value += t; return this; } }

// ---------------- documentos ----------------
const rel = (u) => path.relative(ROOT, typeof u === 'string' ? path.resolve(ROOT, u) : u.fsPath).split(path.sep).join('/');
const tool = (name, args) => call('tool', { name, args });
function makeDoc(uri, text) {
  const lines = text.split('\n');
  const offsetAt = (p) => { let o = 0; for (let i = 0; i < p.line && i < lines.length; i++) o += lines[i].length + 1; return o + Math.min(p.character, (lines[p.line] || '').length); };
  return {
    uri, fileName: uri.fsPath, isUntitled: false, isDirty: false, version: 1, eol: 1,
    languageId: languageOf(uri.fsPath), lineCount: lines.length,
    getText: (r) => (r ? text.slice(offsetAt(r.start), offsetAt(r.end)) : text),
    lineAt: (l) => { const n = typeof l === 'number' ? l : l.line; const t = lines[n] || ''; return { lineNumber: n, text: t, range: new Range(n, 0, n, t.length), isEmptyOrWhitespace: !t.trim(), firstNonWhitespaceCharacterIndex: t.length - t.trimStart().length }; },
    offsetAt,
    positionAt: (o) => { let l = 0; while (l < lines.length - 1 && o > lines[l].length) { o -= lines[l].length + 1; l++; } return new Position(l, o); },
    save: async () => true,
  };
}
function languageOf(f) {
  const ext = path.extname(f).slice(1);
  return { js: 'javascript', ts: 'typescript', py: 'python', rs: 'rust', go: 'go', md: 'markdown', json: 'json', sh: 'shellscript', c: 'c', cpp: 'cpp', java: 'java', php: 'php', rb: 'ruby', lua: 'lua', html: 'html', css: 'css' }[ext] || ext || 'plaintext';
}
async function openDoc(u) {
  const uri = typeof u === 'string' ? Uri.file(u) : u && u.fsPath ? u : Uri.file(u.fileName || '');
  const text = await tool('read_file', { path: rel(uri) });
  return makeDoc(uri, text);
}
async function applyEdit(we) {
  for (const [uri, opts] of we.creates) {
    try { await tool('read_file', { path: rel(uri) }); if (!opts.overwrite) continue; } catch {}
    await tool('write_file', { path: rel(uri), content: '' });
  }
  for (const [fsPath, edits] of we.edits) {
    const uri = new Uri('file', fsPath);
    const doc = await openDoc(uri);
    let text = doc.getText();
    const sorted = edits.map((e) => [doc.offsetAt(e.range.start), doc.offsetAt(e.range.end), e.newText]).sort((a, b) => b[0] - a[0]);
    for (const [s, e, t] of sorted) text = text.slice(0, s) + t + text.slice(e);
    await tool('write_file', { path: rel(uri), content: text });
  }
  return true;
}

// ---------------- la API ----------------
const commands = new Map();
const configs = {}; // sección → valores por defecto (de contributes.configuration)
function getConfiguration(section) {
  const full = (k) => (section ? section + '.' + k : k);
  const user = readJSON(path.join(STORAGE, 'settings.json')) || {};
  return {
    get: (k, def) => { const f = full(k); return f in user ? user[f] : f in configs ? configs[f] : def; },
    has: (k) => full(k) in user || full(k) in configs,
    inspect: (k) => ({ key: full(k), defaultValue: configs[full(k)], globalValue: user[full(k)] }),
    update: async (k, v) => { user[full(k)] = v; writeJSON(path.join(STORAGE, 'settings.json'), user); },
  };
}
function readJSON(f) { try { return JSON.parse(fs.readFileSync(f, 'utf8')); } catch { return null; } }
function writeJSON(f, v) { fs.mkdirSync(path.dirname(f), { recursive: true }); fs.writeFileSync(f, JSON.stringify(v, null, 2)); }
function memento(f) {
  let data = readJSON(f) || {};
  return { get: (k, d) => (k in data ? data[k] : d), update: async (k, v) => { data[k] = v; writeJSON(f, data); }, keys: () => Object.keys(data), setKeysForSync() {} };
}
const message = (level) => async (text, ...items) => {
  items = items.filter((i) => typeof i === 'string' || (i && i.title));
  const r = await call('message', { level, text: String(text), items: items.map((i) => (typeof i === 'string' ? i : i.title)) });
  return r == null ? undefined : items.find((i) => (typeof i === 'string' ? i : i.title) === r);
};
const statusItems = new Map();
let statusSeq = 0;
const vscode = {
  version: '1.95.0-colabide',
  Position, Range, Selection, Uri, EventEmitter, Disposable, TextEdit, WorkspaceEdit, ThemeColor, ThemeIcon, MarkdownString, ...enums,
  CancellationTokenSource: class { constructor() { this.token = { isCancellationRequested: false, onCancellationRequested: () => disposable() }; } cancel() { this.token.isCancellationRequested = true; } dispose() {} },
  commands: {
    registerCommand: (id, fn, thisArg) => { commands.set(id, fn.bind(thisArg)); return disposable(() => commands.delete(id)); },
    registerTextEditorCommand: (id, fn) => { commands.set(id, async (...a) => fn(vscode.window.activeTextEditor, { replace() {}, insert() {}, delete() {} }, ...a)); return disposable(() => commands.delete(id)); },
    executeCommand: async (id, ...args) => (commands.has(id) ? commands.get(id)(...args) : call('command', { id, args })),
    getCommands: async () => [...commands.keys()],
  },
  window: {
    showInformationMessage: message('info'), showWarningMessage: message('warning'), showErrorMessage: message('error'),
    showInputBox: async (o = {}) => call('input', { prompt: o.prompt || o.title || '', value: o.value || '', placeHolder: o.placeHolder || '' }),
    showQuickPick: async (items, o = {}) => {
      items = await items;
      const labels = items.map((i) => (typeof i === 'string' ? i : i.label));
      const r = await call('pick', { items: labels, placeHolder: o.placeHolder || o.title || '' });
      return r == null ? undefined : items[labels.indexOf(r)];
    },
    createOutputChannel: (name) => ({ name, append: (t) => notify('output', { channel: name, text: String(t) }), appendLine: (t) => notify('output', { channel: name, text: t + '\n' }), clear() {}, show() {}, hide() {}, dispose() {}, replace() {} }),
    createStatusBarItem: () => {
      const id = ++statusSeq;
      const item = { text: '', tooltip: '', command: undefined, show() { statusItems.set(id, item); notify('status', [...statusItems.values()].map((s) => ({ text: s.text, tooltip: String(s.tooltip || ''), command: typeof s.command === 'string' ? s.command : s.command && s.command.command }))); }, hide() { statusItems.delete(id); this.show.call({ ...item }); statusItems.delete(id); }, dispose() { item.hide(); } };
      return item;
    },
    setStatusBarMessage: (t) => { notify('output', { channel: 'estado', text: t + '\n' }); return disposable(); },
    withProgress: async (o, task) => task({ report() {} }, { isCancellationRequested: false, onCancellationRequested: () => disposable() }),
    get activeTextEditor() { return activeEditor; },
    get visibleTextEditors() { return activeEditor ? [activeEditor] : []; },
    onDidChangeActiveTextEditor: new EventEmitter().event, onDidChangeTextEditorSelection: new EventEmitter().event, onDidChangeVisibleTextEditors: new EventEmitter().event,
    showTextDocument: async (d) => { notify('open', { path: rel(d.uri || d) }); return activeEditor; },
    createWebviewPanel: stub('window.createWebviewPanel'), createTreeView: stub('window.createTreeView'), registerTreeDataProvider: stub('window.registerTreeDataProvider'),
    createTerminal: stub('window.createTerminal'), createTextEditorDecorationType: stub('window.createTextEditorDecorationType'),
  },
  workspace: {
    get rootPath() { return ROOT; },
    get workspaceFolders() { return [{ uri: Uri.file(ROOT), name: path.basename(ROOT), index: 0 }]; },
    get name() { return path.basename(ROOT); },
    getWorkspaceFolder: () => ({ uri: Uri.file(ROOT), name: path.basename(ROOT), index: 0 }),
    asRelativePath: (p) => rel(p),
    getConfiguration,
    openTextDocument: async (u) => (u && typeof u === 'object' && 'content' in u ? makeDoc(new Uri('untitled', 'sin-titulo'), u.content) : openDoc(u)),
    applyEdit,
    findFiles: async (include, exclude, max) => {
      const list = (await tool('list_files', {})).split('\n').filter(Boolean);
      const re = globRe(typeof include === 'string' ? include : include.pattern);
      const ex = exclude ? globRe(typeof exclude === 'string' ? exclude : exclude.pattern) : null;
      return list.filter((f) => re.test(f) && !(ex && ex.test(f))).slice(0, max || Infinity).map((f) => Uri.file(f));
    },
    fs: {
      readFile: async (u) => Buffer.from(await tool('read_file', { path: rel(u) }), 'utf8'),
      writeFile: async (u, data) => { await tool('write_file', { path: rel(u), content: Buffer.from(data).toString('utf8') }); },
      stat: async (u) => { const s = fs.statSync(u.fsPath); return { type: s.isDirectory() ? 2 : 1, size: s.size, mtime: s.mtimeMs, ctime: s.ctimeMs }; },
      readDirectory: async (u) => fs.readdirSync(u.fsPath, { withFileTypes: true }).map((d) => [d.name, d.isDirectory() ? 2 : 1]),
      createDirectory: async (u) => { fs.mkdirSync(u.fsPath, { recursive: true }); },
      delete: stub('workspace.fs.delete'), rename: stub('workspace.fs.rename'), copy: stub('workspace.fs.copy'),
    },
    textDocuments: [],
    onDidChangeConfiguration: new EventEmitter().event, onDidSaveTextDocument: new EventEmitter().event, onDidOpenTextDocument: new EventEmitter().event,
    onDidChangeTextDocument: new EventEmitter().event, onDidCloseTextDocument: new EventEmitter().event, onDidChangeWorkspaceFolders: new EventEmitter().event,
    createFileSystemWatcher: () => ({ onDidChange: () => disposable(), onDidCreate: () => disposable(), onDidDelete: () => disposable(), dispose() {} }),
    registerTextDocumentContentProvider: stub('workspace.registerTextDocumentContentProvider'),
  },
  env: { appName: 'ColabIDE', appRoot: ROOT, language: process.env.LANG ? process.env.LANG.slice(0, 2) : 'es', machineId: 'colabide', sessionId: String(process.pid), uriScheme: 'colabide', clipboard: { readText: async () => '', writeText: async () => {} }, openExternal: async (u) => { notify('output', { channel: 'enlaces', text: String(u) + '\n' }); return true; } },
  extensions: { getExtension: () => undefined, all: [], onDidChange: new EventEmitter().event },
  languages: new Proxy({ getLanguages: async () => ['plaintext'], createDiagnosticCollection: () => ({ set() {}, delete() {}, clear() {}, dispose() {}, forEach() {} }) }, { get: (t, p) => (p in t ? t[p] : stub('languages.' + String(p))) }),
};
for (const k of ['debug', 'tasks', 'scm', 'comments', 'authentication', 'notebooks', 'tests', 'chat', 'lm']) vscode[k] = stub(k);
let activeEditor;

function globRe(g) {
  let s = '';
  for (let i = 0; i < g.length; i++) {
    const c = g[i];
    if (c === '*') { if (g[i + 1] === '*') { s += '.*'; i++; if (g[i + 1] === '/') i++; } else s += '[^/]*'; }
    else if (c === '?') s += '[^/]';
    else if (c === '{') { const e = g.indexOf('}', i); s += '(' + g.slice(i + 1, e).split(',').map((x) => x.replace(/[.+^$()|[\]\\]/g, '\\$&').replace(/\*/g, '[^/]*')).join('|') + ')'; i = e; }
    else s += c.replace(/[.+^$()|[\]\\]/g, '\\$&');
  }
  return new RegExp('^' + s + '$');
}

// require('vscode') → nuestro objeto.
const origLoad = Module._load;
Module._load = function (req, parent, isMain) { return req === 'vscode' ? vscode : origLoad.apply(this, arguments); };

// ---------------- extensiones ----------------
const exts = new Map(); // id → {pkg, dir, mod, ctx, active}
function load(dir) {
  const pkg = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
  const id = (pkg.publisher || 'local') + '.' + pkg.name;
  const props = (pkg.contributes && pkg.contributes.configuration) || [];
  for (const c of Array.isArray(props) ? props : [props]) for (const [k, v] of Object.entries(c.properties || {})) if ('default' in v) configs[k] = v.default;
  exts.set(id, { pkg, dir, id, active: false });
  return id;
}
async function activate(id) {
  const e = exts.get(id);
  if (!e || e.active) return;
  e.active = true;
  const store = path.join(STORAGE, id);
  const ctx = {
    subscriptions: [], extensionPath: e.dir, extensionUri: Uri.file(e.dir), extensionMode: 1,
    globalState: memento(path.join(store, 'global.json')), workspaceState: memento(path.join(store, 'workspace.json')),
    storagePath: store, globalStoragePath: store, logPath: store, storageUri: Uri.file(store), globalStorageUri: Uri.file(store), logUri: Uri.file(store),
    asAbsolutePath: (p) => path.join(e.dir, p), secrets: { get: async () => undefined, store: async () => {}, delete: async () => {}, onDidChange: () => disposable() },
    environmentVariableCollection: stub('context.environmentVariableCollection'), extension: { id, packageJSON: e.pkg, extensionPath: e.dir },
  };
  e.ctx = ctx;
  if (!e.pkg.main) return;
  e.mod = require(path.resolve(e.dir, e.pkg.main));
  if (e.mod.activate) await e.mod.activate(ctx);
  log('activada', id);
}
function commandsOf(e) {
  return ((e.pkg.contributes && e.pkg.contributes.commands) || []).map((c) => ({ command: c.command, title: c.title, category: c.category || e.pkg.displayName || e.pkg.name, extension: e.id }));
}
function shouldStart(e) {
  const ev = e.pkg.activationEvents || [];
  return ev.includes('*') || ev.includes('onStartupFinished') || ev.some((x) => x.startsWith('workspaceContains:'));
}

// ---------------- protocolo ----------------
const handlers = {
  async init({ dirs }) {
    const ids = [];
    for (const d of dirs) try { ids.push(load(d)); } catch (err) { notify('log', { text: 'no se pudo cargar ' + d + ': ' + err.message }); }
    for (const id of ids) if (shouldStart(exts.get(id))) await activate(id).catch((err) => notify('log', { text: id + ': ' + err.stack }));
    return { extensions: ids.map((id) => ({ id, name: exts.get(id).pkg.displayName || exts.get(id).pkg.name, active: exts.get(id).active })), commands: [...exts.values()].flatMap(commandsOf) };
  },
  async execute({ command, args }) {
    if (!commands.has(command)) {
      // Activación perezosa: onCommand o el comando está en contributes.commands.
      for (const e of exts.values()) {
        const ev = e.pkg.activationEvents || [];
        if (!e.active && (ev.includes('onCommand:' + command) || commandsOf(e).some((c) => c.command === command))) await activate(e.id);
      }
    }
    const fn = commands.get(command);
    if (!fn) throw new Error('comando desconocido: ' + command);
    const r = await fn(...(args || []));
    return r === undefined ? null : JSON.parse(JSON.stringify(r, (k, v) => (v instanceof Uri ? v.toJSON() : v)) || 'null');
  },
  async editor({ path: p, text, line, character }) {
    // La UI dice qué archivo y posición están activos.
    if (!p) { activeEditor = undefined; return null; }
    const uri = Uri.file(p);
    const doc = makeDoc(uri, text || '');
    const pos = new Position(line || 0, character || 0);
    activeEditor = { document: doc, selection: new Selection(pos, pos), selections: [new Selection(pos, pos)], options: {}, edit: async (cb) => { const we = new WorkspaceEdit(); cb({ replace: (r, t) => we.replace(uri, r, t), insert: (q, t) => we.insert(uri, q, t), delete: (r) => we.delete(uri, r) }); return applyEdit(we); }, revealRange() {}, setDecorations() {} };
    return null;
  },
  async shutdown() {
    for (const e of exts.values()) if (e.mod && e.mod.deactivate) try { await e.mod.deactivate(); } catch {}
    setTimeout(() => process.exit(0), 10);
    return null;
  },
};

readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  let m;
  try { m = JSON.parse(line); } catch { return; }
  if (m.method === undefined && m.id && pending.has(m.id)) {
    const p = pending.get(m.id); pending.delete(m.id);
    m.error ? p.rej(new Error(m.error.message || String(m.error))) : p.res(m.result);
    return;
  }
  const h = handlers[m.method];
  try {
    if (!h) throw new Error('método desconocido: ' + m.method);
    const result = await h(m.params || {});
    if (m.id !== undefined) send({ jsonrpc: '2.0', id: m.id, result });
  } catch (err) {
    if (m.id !== undefined) send({ jsonrpc: '2.0', id: m.id, error: { code: -32000, message: err.message } });
    log(err.stack);
  }
}).on('close', () => process.exit(0));
process.on('unhandledRejection', (e) => notify('log', { text: 'promesa rechazada: ' + (e && e.stack || e) }));
