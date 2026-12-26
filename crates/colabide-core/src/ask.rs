//! Preguntas del core al orquestador (Go) con respuesta asíncrona.
//! El core emite un evento con un request_id y espera a que Go llame a
//! `core_respond` con la decisión. Mismo patrón que el oneshot de LocalSend.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::protocol::{CoreEvent, Decision, Emitter};

pub struct Asker {
    pending: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
    emit: Emitter,
}

/// Quita la pregunta pendiente aunque el handler HTTP se cancele a medias.
struct PendingGuard<'a> {
    asker: &'a Asker,
    id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut p) = self.asker.pending.lock() {
            p.remove(&self.id);
        }
    }
}

impl Asker {
    pub fn new(emit: Emitter) -> Arc<Self> {
        Arc::new(Self { pending: Mutex::new(HashMap::new()), emit })
    }

    /// Emite `ev` y espera la decisión. None si nadie responde a tiempo.
    pub async fn ask(&self, request_id: &str, ev: CoreEvent, timeout: Duration) -> Option<Decision> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().ok()?.insert(request_id.to_string(), tx);
        let _guard = PendingGuard { asker: self, id: request_id.to_string() };
        (self.emit)(ev);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(d)) => Some(d),
            _ => None,
        }
    }

    /// Entrega la decisión de Go. false si la pregunta ya no existe (caducó).
    pub fn respond(&self, d: Decision) -> bool {
        let tx = self.pending.lock().ok().and_then(|mut p| p.remove(&d.request_id));
        tx.map(|tx| tx.send(d).is_ok()).unwrap_or(false)
    }
}
