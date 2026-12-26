//! Cliente de APIs (Fase 10): la UI sólo edita y muestra; colabide-go hace las peticiones
//! (api.send), guarda las colecciones en <proyecto>/.colabide/http/ y los secretos aparte
//! (env.local.json, nunca compartidos). Invitado: todo pasa por el anfitrión con sus permisos.

use std::cell::RefCell;

use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::jsontree;
use crate::{Api, ApiDiscRow, ApiRow, MainWindow, Rpc};

const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const BODIES: [&str; 6] = ["none", "json", "text", "xml", "form", "multipart"];
const AUTHS: [&str; 4] = ["none", "bearer", "basic", "apikey"];
const HISTORY_SHOWN: usize = 20;

#[derive(Default)]
struct State {
    store: Value,
    history: Vec<Value>,
    /// Petición abierta: (colección, índice) si está guardada.
    cur: Option<(usize, usize)>,
    /// Id de la última petición enviada (para cancelarla).
    sending: String,
    next: u64,
    /// Tras guardar con secretos movidos: volver a mostrar la petición abierta al recargar.
    reshow: bool,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// ¿Merece la pena intentar el árbol? Por el tipo de contenido o porque empieza como JSON.
pub fn looks_json(body: &str, content_type: &str) -> bool {
    let t = body.trim_start();
    content_type.to_ascii_lowercase().contains("json") || t.starts_with('{') || t.starts_with('[')
}

/// Si la respuesta es JSON (objeto o array) la enseña la vista JSON (jsontree, vista SLOT_API);
/// si no, queda la vista de texto.
pub fn show_json(ui: &MainWindow, body: &str, content_type: &str) {
    let is_json = looks_json(body, content_type) && jsontree::show(ui, jsontree::SLOT_API, body);
    api(ui).set_resp_json(is_json);
}

fn api(ui: &MainWindow) -> Api<'_> {
    ui.global::<Api>()
}

// ---------------- texto ↔ listas clave/valor ----------------

/// "clave = valor" o "clave: valor" por línea; "#" delante = desactivada.
pub fn kv_parse(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() {
                return None;
            }
            let (on, l) = match l.strip_prefix('#') {
                Some(rest) => (false, rest.trim_start()),
                None => (true, l),
            };
            let cut = [l.find(':'), l.find('=')].into_iter().flatten().min();
            let (k, v) = match cut {
                Some(i) => (l[..i].trim(), l[i + 1..].trim()),
                None => (l, ""),
            };
            (!k.is_empty()).then(|| json!({ "k": k, "v": v, "on": on }))
        })
        .collect()
}

pub fn kv_text(v: &Value, sep: &str) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let off = if p["on"].as_bool().unwrap_or(true) { "" } else { "# " };
            format!("{off}{}{sep}{}", p["k"].as_str().unwrap_or(""), p["v"].as_str().unwrap_or(""))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------- formulario ↔ petición ----------------

fn request_of(ui: &MainWindow) -> Value {
    let a = api(ui);
    let body_type = BODIES.get(a.get_body_index() as usize).copied().unwrap_or("none");
    let auth_type = AUTHS.get(a.get_auth_index() as usize).copied().unwrap_or("none");
    let auth = match auth_type {
        "bearer" => json!({ "type": "bearer", "token": a.get_auth_a().as_str() }),
        "basic" => json!({ "type": "basic", "user": a.get_auth_a().as_str(), "pass": a.get_auth_b().as_str() }),
        "apikey" => json!({
            "type": "apikey", "key": a.get_auth_a().as_str(), "value": a.get_auth_b().as_str(),
            "in": if a.get_auth_in() == 1 { "query" } else { "header" },
        }),
        _ => json!({}),
    };
    let form = matches!(body_type, "form" | "multipart");
    let id = ST.with(|s| {
        let s = s.borrow();
        s.cur.and_then(|(c, i)| s.store["collections"][c]["requests"][i]["id"].as_str().map(str::to_string))
    });
    json!({
        "id": id.unwrap_or_default(),
        "name": a.get_name().as_str(),
        "method": METHODS.get(a.get_method_index() as usize).copied().unwrap_or("GET"),
        "url": a.get_url().trim(),
        "params": kv_parse(&a.get_params()),
        "headers": kv_parse(&a.get_headers()),
        "body_type": body_type,
        "body": if form { String::new() } else { a.get_body().to_string() },
        "form": if form { kv_parse(&a.get_body()) } else { vec![] },
        "auth": auth,
    })
}

fn show_request(ui: &MainWindow, r: &Value) {
    let a = api(ui);
    let str_of = |k: &str| SharedString::from(r[k].as_str().unwrap_or(""));
    let method = r["method"].as_str().unwrap_or("GET").to_uppercase();
    a.set_method_index(METHODS.iter().position(|m| *m == method).unwrap_or(0) as i32);
    a.set_url(str_of("url"));
    a.set_name(str_of("name"));
    a.set_params(kv_text(&r["params"], " = ").into());
    a.set_headers(kv_text(&r["headers"], ": ").into());
    let bt = r["body_type"].as_str().unwrap_or("none");
    a.set_body_index(BODIES.iter().position(|b| *b == bt).unwrap_or(0) as i32);
    a.set_body(if matches!(bt, "form" | "multipart") { kv_text(&r["form"], " = ").into() } else { str_of("body") });
    let au = &r["auth"];
    let at = au["type"].as_str().unwrap_or("none");
    a.set_auth_index(AUTHS.iter().position(|x| *x == at).unwrap_or(0) as i32);
    let (x, y) = match at {
        "bearer" => (au["token"].as_str().unwrap_or(""), ""),
        "basic" => (au["user"].as_str().unwrap_or(""), au["pass"].as_str().unwrap_or("")),
        "apikey" => (au["key"].as_str().unwrap_or(""), au["value"].as_str().unwrap_or("")),
        _ => ("", ""),
    };
    a.set_auth_a(x.into());
    a.set_auth_b(y.into());
    a.set_auth_in(if au["in"] == "query" { 1 } else { 0 });
    crate::front_view(ui, "api");
}

fn clear_response(ui: &MainWindow) {
    let a = api(ui);
    jsontree::show(ui, jsontree::SLOT_API, "");
    a.set_resp_json(false);
    a.set_code(0);
    a.set_status("".into());
    a.set_resp_info("".into());
    a.set_resp_body("".into());
    a.set_resp_headers("".into());
}

// ---------------- listas ----------------

fn short_url(u: &str) -> String {
    let u = u.split_once("://").map(|x| x.1).unwrap_or(u);
    u.chars().take(60).collect()
}

fn render(ui: &MainWindow) {
    let a = api(ui);
    ST.with(|s| {
        let s = s.borrow();
        let mut rows = Vec::new();
        let cols = s.store["collections"].as_array().cloned().unwrap_or_default();
        for (c, col) in cols.iter().enumerate() {
            rows.push(ApiRow { kind: "col".into(), name: col["name"].as_str().unwrap_or("Colección").to_uppercase().into(), col: c as i32, ..Default::default() });
            for (i, r) in col["requests"].as_array().into_iter().flatten().enumerate() {
                let name = r["name"].as_str().filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| short_url(r["url"].as_str().unwrap_or("")));
                rows.push(ApiRow {
                    kind: "req".into(),
                    name: name.into(),
                    method: r["method"].as_str().unwrap_or("GET").to_uppercase().into(),
                    col: c as i32,
                    idx: i as i32,
                    active: s.cur == Some((c, i)),
                    ..Default::default()
                });
            }
        }
        if !s.history.is_empty() {
            rows.push(ApiRow { kind: "histhead".into(), name: "HISTORIAL".into(), ..Default::default() });
            for (i, h) in s.history.iter().take(HISTORY_SHOWN).enumerate() {
                let r = &h["request"];
                let detail = match h["status"].as_i64() {
                    Some(code) => format!("{code} · {} ms", h["time_ms"].as_i64().unwrap_or(0)),
                    None => "error".into(),
                };
                rows.push(ApiRow {
                    kind: "hist".into(),
                    name: short_url(r["url"].as_str().unwrap_or("")).into(),
                    method: r["method"].as_str().unwrap_or("GET").to_uppercase().into(),
                    detail: detail.into(),
                    idx: i as i32,
                    ..Default::default()
                });
            }
        }
        a.set_rows(ModelRc::new(VecModel::from(rows)));
        let mut names: Vec<SharedString> = cols.iter().map(|c| SharedString::from(c["name"].as_str().unwrap_or("Colección"))).collect();
        if names.is_empty() {
            names.push("Peticiones".into());
        }
        a.set_collections(ModelRc::new(VecModel::from(names)));
        let mut envs: Vec<SharedString> = vec!["Sin entorno".into()];
        let active = s.store["active"].as_str().unwrap_or("");
        let mut idx = 0;
        for (i, e) in s.store["environments"].as_array().into_iter().flatten().enumerate() {
            let n = e["name"].as_str().unwrap_or("");
            if n == active && !n.is_empty() {
                idx = i + 1;
            }
            envs.push(n.into());
        }
        a.set_envs(ModelRc::new(VecModel::from(envs)));
        a.set_env_index(idx as i32);
        a.set_env_text(env_text(&s.store, active).into());
        a.set_where(match s.cur {
            Some((c, _)) => format!("guardada en {}", s.store["collections"][c]["name"].as_str().unwrap_or("")).into(),
            None => "sin guardar".into(),
        });
    });
}

/// Variables del entorno para editarlas: las compartidas y, con "!", las de este equipo.
fn env_text(store: &Value, env: &str) -> String {
    if env.is_empty() {
        return String::new();
    }
    let mut out = Vec::new();
    if let Some(e) = store["environments"].as_array().into_iter().flatten().find(|e| e["name"] == env) {
        let mut vars: Vec<(&String, &Value)> = e["vars"].as_object().into_iter().flatten().collect();
        vars.sort_by(|a, b| a.0.cmp(b.0));
        out.extend(vars.into_iter().map(|(k, v)| format!("{k} = {}", v.as_str().unwrap_or(""))));
    }
    if let Some(l) = store["local"][env].as_object() {
        let mut vars: Vec<(&String, &Value)> = l.iter().collect();
        vars.sort_by(|a, b| a.0.cmp(b.0));
        out.extend(vars.into_iter().map(|(k, v)| format!("!{k} = {}", v.as_str().unwrap_or(""))));
    }
    out.join("\n")
}

/// Reparte el texto del editor de variables: (compartidas, sólo en este equipo).
pub fn env_split(text: &str) -> (serde_json::Map<String, Value>, serde_json::Map<String, Value>) {
    let (mut shared, mut local) = (serde_json::Map::new(), serde_json::Map::new());
    for l in text.lines() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (secret, l) = match l.strip_prefix('!') {
            Some(r) => (true, r.trim_start()),
            None => (false, l),
        };
        let Some((k, v)) = l.split_once('=') else { continue };
        let (k, v) = (k.trim().to_string(), Value::String(v.trim().to_string()));
        if k.is_empty() {
            continue;
        }
        if secret {
            shared.remove(&k);
            local.insert(k, v);
        } else {
            shared.insert(k, v);
        }
    }
    (shared, local)
}

fn save_store(rpc: &Rpc) {
    let store = ST.with(|s| s.borrow().store.clone());
    rpc.call("api.save", store);
}

fn ensure_store(s: &mut State) {
    if !s.store.is_object() {
        s.store = json!({});
    }
    for k in ["collections", "environments"] {
        if !s.store[k].is_array() {
            s.store[k] = json!([]);
        }
    }
}

// ---------------- callbacks ----------------

pub fn setup(ui: &MainWindow, rpc: &Rpc) {
    let a = api(ui);
    let r = rpc.clone();
    a.on_shown(move || {
        r.call("api.load", json!({}));
        r.call("api.history", json!({}));
    });
    let w = ui.as_weak();
    a.on_new_request(move || {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|s| s.borrow_mut().cur = None);
        show_request(&ui, &json!({ "method": "GET", "url": "", "name": "" }));
        let a = api(&ui);
        a.set_tab("params".into());
        a.set_resp_tab("body".into());
        a.set_msg("".into());
        clear_response(&ui);
        render(&ui);
        // Si ya había una petición vacía a la vista no cambiaba nada y parecía que el botón no
        // hacía caso: el foco va a la URL (tras crearse la vista, si acaba de abrirse).
        let w = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(60), move || {
            if let Some(ui) = w.upgrade() {
                let a = api(&ui);
                a.set_focus_url(a.get_focus_url().wrapping_add(1));
            }
        });
    });
    let w = ui.as_weak();
    a.on_pick(move |row| {
        let Some(ui) = w.upgrade() else { return };
        let req = ST.with(|s| {
            let mut s = s.borrow_mut();
            if row.kind == "req" {
                s.cur = Some((row.col as usize, row.idx as usize));
                s.store["collections"][row.col as usize]["requests"][row.idx as usize].clone()
            } else {
                s.cur = None;
                s.history.get(row.idx as usize).map(|h| h["request"].clone()).unwrap_or_default()
            }
        });
        show_request(&ui, &req);
        if row.kind == "req" {
            api(&ui).set_col_index(row.col);
        }
        clear_response(&ui);
        render(&ui);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_remove(move |row| {
        let Some(ui) = w.upgrade() else { return };
        if row.kind != "req" {
            return;
        }
        ST.with(|s| {
            let mut s = s.borrow_mut();
            let (c, i) = (row.col as usize, row.idx as usize);
            if let Some(list) = s.store["collections"][c]["requests"].as_array_mut()
                && i < list.len()
            {
                list.remove(i);
            }
            s.cur = match s.cur {
                Some((cc, ci)) if cc == c && ci == i => None,
                Some((cc, ci)) if cc == c && ci > i => Some((cc, ci - 1)),
                x => x,
            };
        });
        save_store(&r);
        render(&ui);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_send(move || {
        let Some(ui) = w.upgrade() else { return };
        let req = request_of(&ui);
        if req["url"].as_str().unwrap_or("").is_empty() {
            api(&ui).set_msg("Escribe la URL.".into());
            return;
        }
        let (id, env) = ST.with(|s| {
            let mut s = s.borrow_mut();
            s.next += 1;
            s.sending = format!("ui-{}", s.next);
            (s.sending.clone(), s.store["active"].as_str().unwrap_or("").to_string())
        });
        let a = api(&ui);
        a.set_msg("".into());
        a.set_busy(true);
        clear_response(&ui);
        r.call("api.send", json!({ "id": id, "request": req, "env": env }));
    });
    let r = rpc.clone();
    a.on_cancel(move || {
        let id = ST.with(|s| s.borrow().sending.clone());
        r.call("api.cancel", json!({ "id": id }));
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_save(move || {
        let Some(ui) = w.upgrade() else { return };
        let mut req = request_of(&ui);
        let col = api(&ui).get_col_index().max(0) as usize;
        ST.with(|s| {
            let mut s = s.borrow_mut();
            ensure_store(&mut s);
            if req["id"].as_str().unwrap_or("").is_empty() {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
                req["id"] = json!(format!("r{now:x}"));
            }
            if req["name"].as_str().unwrap_or("").is_empty() {
                req["name"] = json!(format!("{} {}", req["method"].as_str().unwrap_or(""), short_url(req["url"].as_str().unwrap_or(""))));
            }
            let cols = s.store["collections"].as_array_mut().expect("lista");
            if cols.is_empty() {
                cols.push(json!({ "name": "Peticiones", "requests": [] }));
            }
            let col = col.min(cols.len() - 1);
            match s.cur {
                // Misma colección: se reemplaza; otra: se mueve.
                Some((c, i)) if c == col => s.store["collections"][c]["requests"][i] = req.clone(),
                cur => {
                    if let Some((c, i)) = cur
                        && let Some(list) = s.store["collections"][c]["requests"].as_array_mut()
                        && i < list.len()
                    {
                        list.remove(i);
                    }
                    let list = s.store["collections"][col]["requests"].as_array_mut();
                    let list = match list {
                        Some(l) => l,
                        None => {
                            s.store["collections"][col]["requests"] = json!([]);
                            s.store["collections"][col]["requests"].as_array_mut().expect("lista")
                        }
                    };
                    list.push(req.clone());
                    let n = list.len() - 1;
                    s.cur = Some((col, n));
                }
            }
        });
        api(&ui).set_name(req["name"].as_str().unwrap_or("").into());
        save_store(&r);
        render(&ui);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_copy_curl(move || {
        let Some(ui) = w.upgrade() else { return };
        r.call("api.curl", json!({ "request": request_of(&ui) }));
    });
    let r = rpc.clone();
    let r2 = rpc.clone();
    let w2 = ui.as_weak();
    a.on_discover(move |url| {
        let Some(ui) = w2.upgrade() else { return };
        if url.trim().is_empty() {
            return;
        }
        let a = api(&ui);
        a.set_disc_busy(true);
        a.set_disc_msg("Buscando su descripción y sus APIs… (hasta 40 s)".into());
        r2.call("api.discover", json!({ "url": url.as_str() }));
    });
    let w2 = ui.as_weak();
    a.on_disc_pick(move |i| {
        let Some(ui) = w2.upgrade() else { return };
        let Some(req) = DISC.with(|d| d.borrow().1.get(i.max(0) as usize).cloned().flatten()) else { return };
        ST.with(|s| s.borrow_mut().cur = None);
        show_request(&ui, &req);
        api(&ui).set_tab("params".into());
        clear_response(&ui);
        render(&ui);
    });
    let (w2, r2) = (ui.as_weak(), rpc.clone());
    a.on_disc_add_all(move || {
        let Some(ui) = w2.upgrade() else { return };
        let col = DISC.with(|d| d.borrow().0.clone());
        if col.is_null() {
            return;
        }
        on_result(&ui, &r2, "api.import", &json!({ "collections": [col], "environments": [] }));
    });
    a.on_import(move |text| {
        if !text.trim().is_empty() {
            r.call("api.import", json!({ "text": text.as_str() }));
        }
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_env_picked(move |i| {
        let Some(ui) = w.upgrade() else { return };
        ST.with(|s| {
            let mut s = s.borrow_mut();
            ensure_store(&mut s);
            let name = if i <= 0 { String::new() } else { s.store["environments"][(i - 1) as usize]["name"].as_str().unwrap_or("").to_string() };
            s.store["active"] = json!(name);
        });
        save_store(&r);
        render(&ui);
    });
    let (w, r) = (ui.as_weak(), rpc.clone());
    a.on_env_save(move |text| {
        let Some(ui) = w.upgrade() else { return };
        let guest = api(&ui).get_guest();
        let (shared, local) = env_split(&text);
        ST.with(|s| {
            let mut s = s.borrow_mut();
            ensure_store(&mut s);
            let mut name = s.store["active"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                // Sin entorno elegido: se crea "dev".
                name = "dev".into();
                s.store["active"] = json!(name);
            }
            let envs = s.store["environments"].as_array_mut().expect("lista");
            match envs.iter_mut().find(|e| e["name"] == name.as_str()) {
                Some(e) => e["vars"] = Value::Object(shared),
                None => envs.push(json!({ "name": name, "vars": shared })),
            }
            // Los secretos sólo los guarda el anfitrión en su equipo (un invitado no tiene "local").
            if !guest {
                if !s.store["local"].is_object() {
                    s.store["local"] = json!({});
                }
                s.store["local"][name.as_str()] = Value::Object(local);
            }
        });
        api(&ui).set_msg(if guest { "Variables guardadas en la sala (las de ! no: eres invitado).".into() } else { "Variables guardadas.".into() });
        save_store(&r);
        render(&ui);
    });
    let w = ui.as_weak();
    a.on_copy(move |t| {
        if let Some(ui) = w.upgrade() {
            ui.invoke_copy_text(t);
        }
    });
}

// ---------------- respuestas de colabide-go ----------------

fn size_text(n: i64) -> String {
    match n {
        ..1024 => format!("{n} B"),
        ..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// true si era una respuesta del cliente de APIs.
pub fn on_result(ui: &MainWindow, rpc: &Rpc, method: &str, res: &Value) -> bool {
    let a = api(ui);
    match method {
        "api.load" => {
            ST.with(|s| {
                let mut s = s.borrow_mut();
                s.store = res.clone();
                ensure_store(&mut s);
                // Si la petición abierta ya no existe (la borró otro), queda sin guardar.
                if let Some((c, i)) = s.cur
                    && s.store["collections"][c]["requests"][i].is_null()
                {
                    s.cur = None;
                }
            });
            a.set_guest(ui.get_joined());
            let again = ST.with(|s| {
                let mut s = s.borrow_mut();
                let r = if std::mem::take(&mut s.reshow) { s.cur.map(|(c, i)| s.store["collections"][c]["requests"][i].clone()) } else { None };
                r
            });
            if let Some(r) = again {
                show_request(ui, &r);
            }
            render(ui);
        }
        "api.history" => {
            ST.with(|s| s.borrow_mut().history = res["history"].as_array().cloned().unwrap_or_default());
            render(ui);
        }
        "api.send" => {
            a.set_busy(false);
            let code = res["status"].as_i64().unwrap_or(0);
            a.set_code(code as i32);
            a.set_status(format!("{code} {}", res["status_text"].as_str().unwrap_or("")).trim().to_string().into());
            let mut info = format!("{} ms · {}", res["time_ms"].as_i64().unwrap_or(0), size_text(res["size"].as_i64().unwrap_or(0)));
            if let Some(ct) = res["content_type"].as_str().filter(|c| !c.is_empty()) {
                info.push_str(&format!(" · {ct}"));
            }
            if res["truncated"] == true {
                info.push_str(" · cortada a 2 MB");
            }
            a.set_resp_info(info.into());
            let body = if res["binary"] == true { "(contenido binario: no se muestra)".to_string() } else { res["body"].as_str().unwrap_or("").to_string() };
            show_json(ui, &body, res["content_type"].as_str().unwrap_or(""));
            a.set_resp_body(body.into());
            let headers: Vec<String> =
                res["headers"].as_array().into_iter().flatten().map(|h| format!("{}: {}", h[0].as_str().unwrap_or(""), h[1].as_str().unwrap_or(""))).collect();
            a.set_resp_headers(headers.join("\n").into());
            rpc.call("api.history", json!({}));
        }
        "api.curl" => {
            if let Some(c) = res["curl"].as_str() {
                ui.invoke_copy_text(c.into());
                a.set_msg("curl copiado al portapapeles.".into());
            }
        }
        "api.discover" => {
            let col = res["collection"].clone();
            let (rows, map, msg) = disc_rows(res, &col);
            let n = col["requests"].as_array().map(|l| l.len()).unwrap_or(0);
            DISC.with(|d| *d.borrow_mut() = (col, map));
            a.set_disc_busy(false);
            a.set_disc_msg(msg.into());
            a.set_disc_count(n as i32);
            a.set_disc_rows(ModelRc::new(VecModel::from(rows)));
        }
        "api.import" => {
            let mut n = 0;
            let mut dup = 0;
            ST.with(|s| {
                let mut s = s.borrow_mut();
                ensure_store(&mut s);
                for col in res["collections"].as_array().into_iter().flatten() {
                    let reqs = col["requests"].as_array().cloned().unwrap_or_default();
                    let cols = s.store["collections"].as_array_mut().expect("lista");
                    match cols.iter_mut().find(|c| c["name"] == col["name"]) {
                        Some(c) => {
                            if let Some(l) = c["requests"].as_array_mut() {
                                // Importar dos veces lo mismo no duplica: mismo método y URL ya está.
                                let key = |r: &Value| (r["method"].as_str().unwrap_or("GET").to_uppercase(), r["url"].as_str().unwrap_or("").to_string());
                                for r in reqs {
                                    if !l.iter().any(|x| key(x) == key(&r)) {
                                        n += 1;
                                        l.push(r);
                                    } else {
                                        dup += 1;
                                    }
                                }
                            } else {
                                n += reqs.len();
                                c["requests"] = Value::Array(reqs);
                            }
                        }
                        None => {
                            n += reqs.len();
                            cols.push(col.clone());
                        }
                    }
                }
                for env in res["environments"].as_array().into_iter().flatten() {
                    let envs = s.store["environments"].as_array_mut().expect("lista");
                    match envs.iter_mut().find(|e| e["name"] == env["name"]) {
                        Some(e) => e["vars"] = env["vars"].clone(),
                        None => envs.push(env.clone()),
                    }
                }
            });
            a.set_import_text("".into());
            a.set_import_open(false);
            a.set_msg(if dup > 0 { format!("Importadas {n} peticiones ({dup} ya estaban).") } else { format!("Importadas {n} peticiones.") }.into());
            save_store(rpc);
            render(ui);
        }
        "api.save" => {
            let moved = res["moved"].as_u64().unwrap_or(0);
            let mut msg = Vec::new();
            if moved > 0 {
                msg.push(format!(
                    "Moví {moved} secreto(s) a tu entorno local (sólo en este equipo, fuera de Git): en la petición queda {{{{variable}}}}. Míralos en «Variables»."
                ));
                ST.with(|s| s.borrow_mut().reshow = true);
                rpc.call("api.load", json!({}));
            }
            if let Some(w) = res["warning"].as_str().filter(|w| !w.is_empty()) {
                msg.push(format!("⚠ {w}"));
            }
            if !msg.is_empty() {
                a.set_msg(msg.join(" ").into());
            }
        }
        "api.cancel" => {}
        _ => return false,
    }
    true
}

thread_local! {
    /// Lo último descubierto: la colección y, por fila de la lista, su petición (None en cabeceras).
    static DISC: std::cell::RefCell<(Value, Vec<Option<Value>>)> = std::cell::RefCell::new((Value::Null, Vec::new()));
}

/// Filas de la lista y la petición de cada una.
pub fn disc_rows(res: &Value, col: &Value) -> (Vec<ApiDiscRow>, Vec<Option<Value>>, String) {
    let r = &res["result"];
    let reqs = col["requests"].as_array().cloned().unwrap_or_default();
    let mut rows = Vec::new();
    let mut map = Vec::new();
    let src = r["source"].as_str().unwrap_or("");
    let eps = r["endpoints"].as_array().cloned().unwrap_or_default();
    let apis = r["apis"].as_array().cloned().unwrap_or_default();
    let base = r["base"].as_str().unwrap_or("");
    let msg = match src {
        "openapi" | "swagger" => format!("{} endpoints de {} ({}).", eps.len(), if r["title"].as_str().unwrap_or("").is_empty() { base } else { r["title"].as_str().unwrap_or("") }, if src == "openapi" { "OpenAPI" } else { "Swagger" }),
        "graphql" => format!("GraphQL en {base}: {} consultas y mutaciones.", eps.len()),
        "wordpress" => format!("{} rutas de la API de WordPress.", eps.len()),
        "apis" => format!("No publica descripción. {} APIs responden{}.", apis.len(), if eps.is_empty() { String::new() } else { format!(" y la URL admite {}", eps.iter().filter_map(|e| e["method"].as_str()).collect::<Vec<_>>().join(", ")) }),
        _ => r["note"].as_str().unwrap_or("No encontré nada.").to_string(),
    };
    let mut last_tag = String::new();
    if !eps.is_empty() && src != "apis" {
        for (k, e) in eps.iter().enumerate() {
            let tag = e["tag"].as_str().unwrap_or("").to_string();
            if !tag.is_empty() && tag != last_tag {
                rows.push(ApiDiscRow { method: "".into(), path: tag.as_str().into(), detail: "".into(), head: true });
                map.push(None);
                last_tag = tag;
            }
            rows.push(ApiDiscRow { method: e["method"].as_str().unwrap_or("").into(), path: e["path"].as_str().unwrap_or("").into(), detail: e["summary"].as_str().unwrap_or("").into(), head: false });
            map.push(reqs.get(k).cloned());
        }
    } else {
        for (k, a) in apis.iter().enumerate() {
            let url = a["url"].as_str().unwrap_or("");
            let shown = url.strip_prefix(base).filter(|s| !s.is_empty()).unwrap_or(url);
            let st = a["status"].as_i64().unwrap_or(0);
            let detail = if st > 0 { format!("{st} · {}", a["note"].as_str().unwrap_or("")) } else { a["note"].as_str().unwrap_or("").to_string() };
            rows.push(ApiDiscRow { method: a["kind"].as_str().unwrap_or("API").to_uppercase().chars().take(6).collect::<String>().into(), path: shown.into(), detail: detail.into(), head: false });
            map.push(reqs.get(k).cloned());
        }
    }
    // Sin desplazamiento propio: con APIs enormes se enseñan las primeras (añadir todos las incluye todas).
    const MAX: usize = 400;
    let mut msg = msg;
    if rows.len() > MAX {
        msg.push_str(&format!(" Se enseñan las primeras {MAX} filas; «Añadir» las incluye todas."));
        rows.truncate(MAX);
        map.truncate(MAX);
    }
    (rows, map, msg)
}

/// Órdenes de prueba de la vista JSON (main.rs, test_cmd): api:resp=<json> | api:tree=on|off
/// | api:json-fila=<n> (como pulsar la flecha de la línea visible n) | api:json-todo=on|off.
/// (El resto de órdenes de la vista: json:api:… en jsontree::test_cmd.)
#[cfg(feature = "pruebas")]
pub fn test_cmd(ui: &MainWindow, c: &str) -> bool {
    let a = api(ui);
    if let Some(body) = c.strip_prefix("resp=") {
        crate::front_view(ui, "api");
        a.set_resp_tab("body".into());
        a.set_code(200);
        a.set_status("200 OK (prueba)".into());
        a.set_resp_body(body.into());
        show_json(ui, body, "application/json");
    } else if let Some(v) = c.strip_prefix("tree=") {
        a.set_resp_tree(v == "on");
    } else if let Some(n) = c.strip_prefix("json-fila=") {
        crate::jsontree::test_cmd(ui, &format!("api:fila={n}"));
    } else if let Some(v) = c.strip_prefix("json-todo=") {
        crate::jsontree::test_cmd(ui, &format!("api:todo={v}"));
    } else {
        return false;
    }
    true
}

/// Estado de la vista JSON de la respuesta para las pruebas (guia.rs): líneas visibles y las
/// primeras tal cual se ven («número flecha sangría texto»).
#[cfg(feature = "pruebas")]
pub fn test_state(ui: &MainWindow) -> Value {
    let a = api(ui);
    let j = crate::jsontree::test_state(ui);
    json!({ "resp_json": a.get_resp_json(), "resp_tree": a.get_resp_tree(), "rows": j["api"]["visible"], "shown": j["api"]["shown"], "focus_url": a.get_focus_url() })
}

pub fn on_error(ui: &MainWindow, method: &str, text: &str) {
    let a = api(ui);
    if method == "api.discover" {
        a.set_disc_busy(false);
        a.set_disc_msg(format!("⚠ {text}").into());
        return;
    }
    if method == "api.send" {
        show_json(ui, "", "");
        a.set_busy(false);
        a.set_code(0);
        a.set_status("Sin respuesta".into());
        a.set_resp_info("".into());
        a.set_resp_body(text.into());
        a.set_resp_headers("".into());
        return;
    }
    a.set_msg(format!("⚠ {text}").into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filas_de_lo_descubierto() {
        let res = json!({ "result": { "source": "openapi", "title": "Tienda", "base": "https://x/api", "endpoints": [
            { "method": "GET", "path": "/a", "tag": "uno", "summary": "Lista" },
            { "method": "POST", "path": "/a", "tag": "uno" },
            { "method": "GET", "path": "/b", "tag": "dos" } ], "apis": [] } });
        let col = json!({ "requests": [ { "method": "GET", "url": "https://x/api/a" }, { "method": "POST", "url": "https://x/api/a" }, { "method": "GET", "url": "https://x/api/b" } ] });
        let (rows, map, msg) = disc_rows(&res, &col);
        assert_eq!(rows.len(), 5, "dos cabeceras de etiqueta");
        assert!(rows[0].head && map[0].is_none());
        assert_eq!(map[4].as_ref().unwrap()["url"], "https://x/api/b");
        assert!(msg.contains("3 endpoints") && msg.contains("Tienda"), "{msg}");
        let res = json!({ "result": { "source": "apis", "base": "https://x", "endpoints": [], "apis": [ { "url": "https://x/api", "kind": "raíz", "status": 200, "note": "application/json" } ] } });
        let col = json!({ "requests": [ { "method": "GET", "url": "https://x/api" } ] });
        let (rows, map, msg) = disc_rows(&res, &col);
        assert_eq!(rows[0].path, "/api");
        assert!(map[0].is_some() && msg.contains("No publica"), "{msg}");
    }

    #[test]
    fn respuesta_json_o_texto() {
        assert!(looks_json("{\"a\":1}", "text/plain"));
        assert!(looks_json("  [1]", ""));
        assert!(looks_json("x", "application/problem+json"), "por el tipo de contenido");
        assert!(!looks_json("<html></html>", "text/html"));
        // El árbol sólo existe si de verdad es un objeto o array válido.
        assert!(jsontree::parse("{\"a\":1}").is_some());
        assert!(jsontree::parse("{\"a\":").is_none());
    }

    #[test]
    fn claves_y_secretos() {
        let kv = kv_parse("q = rust\n# page: 2\nAuthorization: Bearer a=b\n\n  sola  ");
        assert_eq!(kv.len(), 4);
        assert_eq!(kv[0], json!({ "k": "q", "v": "rust", "on": true }));
        assert_eq!(kv[1], json!({ "k": "page", "v": "2", "on": false }));
        assert_eq!(kv[2]["v"], "Bearer a=b");
        assert_eq!(kv[3], json!({ "k": "sola", "v": "", "on": true }));
        assert_eq!(kv_text(&json!(kv[..2]), " = "), "q = rust\n# page = 2");
        let (shared, local) = env_split("base = http://x\n!token = s3cr3t\n# nota\nmal");
        assert_eq!(shared.get("base").unwrap(), "http://x");
        assert_eq!(local.get("token").unwrap(), "s3cr3t");
        assert!(!shared.contains_key("token") && shared.len() == 1);
    }
}
