//! Copiado de DuxCommander (crates/dux-ssh, MIT, ver LICENSE-dux-ssh) para ColabIDE, con lo que
//! usaba de dux-core (entry, names) y dux-vfs (Vfs, LocalVfs) como módulos propios.
//!
//! Conexiones SSH: catálogo de conexiones sin secretos, almacén de secretos,
//! `known_hosts`, cliente con verificación obligatoria de la clave del servidor, panel remoto por
//! SFTP (`SftpVfs` implementa `crate::vfs::Vfs`), transferencias reanudables, terminal remota y
//! gestión de claves.
//!
//! El motor es Rust puro (`russh`, `russh-sftp`, `russh-config`). La API pública es síncrona y
//! bloqueante: cada `Session` lleva su propio runtime de tokio, que nunca se expone. Toda espera
//! tiene tiempo máximo y las operaciones largas aceptan un `&AtomicBool` de cancelación.
//!
//! Reglas de seguridad: la clave del servidor se comprueba contra `known_hosts` antes de
//! autenticar y un cambio de clave bloquea siempre la conexión; los secretos viajan en
//! `secrets::Secret`, que se borra al soltarse y no se puede imprimir; los errores salen como
//! códigos estables y nunca contienen secretos.

pub mod catalog;
pub mod client;
pub mod keys;
pub mod known_hosts;
pub mod secrets;
pub mod sftp;
pub mod terminal;
pub mod transfer;

pub mod vfs;
mod entry;
mod names;

/// Lo que antes venía de dux-core.
pub mod core {
    pub use crate::entry::{Entry, EntryKind};
    pub mod entry {
        pub use crate::entry::*;
    }
    pub mod names {
        pub use crate::names::*;
    }
}

mod error;
mod fsutil;
mod runtime;

pub use error::SshError;
