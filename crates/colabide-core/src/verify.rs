//! Verificación ligera de archivos recibidos, sin antivirus residente.
//! Diseño y motivos en docs/file-verification.md.
//!
//! Todo ocurre en streaming, en el mismo pase en que se escribe el archivo:
//!   1. BLAKE3 global (integridad; el de cada chunk lo comprueba files.rs).
//!   2. Clasificación por magic bytes en el PRIMER chunk (crate infer).
//!   3. Sólo si la clase es de riesgo, se activa SHA-256 para la lista de bloqueo
//!      (las listas públicas como MalwareBazaar publican SHA-256).
//!   4. Heurísticas baratas sobre cabeza y cola (64 KiB cada una por defecto;
//!      1 MiB de cola para comprimidos y documentos, donde está el directorio
//!      central del ZIP): ejecutables, extensión que miente, PDF con
//!      JavaScript/Launch, Office con macros, y en ZIP: ejecutables dentro,
//!      rutas peligrosas (zip slip) y bombas de compresión.
//! Coste: O(1) en memoria, ninguna relectura del disco.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskClass {
    /// Texto/código fuente: el caso más común en un IDE; camino rápido.
    Text,
    Media,
    Document,
    Archive,
    /// ELF, PE, Mach-O, DEX, WASM…
    Executable,
    /// Lanzadores que el SO ejecuta con doble clic (.bat, .ps1, .desktop…).
    Script,
    Unknown,
}

impl RiskClass {
    pub fn is_risky(self) -> bool {
        matches!(self, Self::Executable | Self::Script | Self::Archive | Self::Document | Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Clean,
    /// Va a cuarentena; decide el anfitrión.
    Suspicious { reasons: Vec<String> },
    /// Se borra: integridad rota o hash en lista de bloqueo.
    Rejected { reason: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VerifyConfig {
    pub head_bytes: usize,
    pub tail_bytes: usize,
    pub quarantine_executables: bool,
    pub quarantine_type_mismatch: bool,
    /// Archivo de texto con un SHA-256 hex por línea (formato de MalwareBazaar).
    pub blocklist_path: Option<PathBuf>,
    /// Reglas YARA (archivo .yar o carpeta con varios). Sólo con la feature "yara".
    #[serde(default)]
    pub yara_rules: Option<PathBuf>,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            head_bytes: 64 * 1024,
            tail_bytes: 64 * 1024,
            quarantine_executables: true,
            quarantine_type_mismatch: true,
            blocklist_path: None,
            yara_rules: None,
        }
    }
}

const AUTOEXEC_EXTS: &[&str] = &[
    "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "wsf", "wsh", "hta", "scr", "lnk", "pif", "com", "cpl",
    "msi", "jar", "desktop", "appimage", "run",
];
/// Cola que se guarda para comprimidos y documentos (directorio central del ZIP).
const ARCHIVE_TAIL_BYTES: usize = 1024 * 1024;
/// Extensiones peligrosas dentro de un comprimido.
const DANGEROUS_IN_ARCHIVE: &[&str] = &[
    "exe", "scr", "bat", "cmd", "ps1", "lnk", "vbs", "vbe", "hta", "msi", "com", "pif", "jar", "wsf", "cpl", "dll",
];
const EXEC_EXTS: &[&str] = &["exe", "dll", "so", "dylib", "elf", "bin", "apk", "dex", "wasm", "out"];
const MEDIA_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "mp3", "ogg", "wav", "flac", "mp4", "mkv",
    "webm", "mov", "avi", "ttf", "otf", "woff", "woff2",
];
const DOC_EXTS: &[&str] = &["pdf", "doc", "docx", "docm", "xls", "xlsx", "xlsm", "ppt", "pptx", "pptm", "odt", "ods", "odp", "rtf", "epub"];

pub struct VerifyOutcome {
    pub verdict: Verdict,
    pub class: RiskClass,
    pub mime: Option<String>,
    pub blake3: Option<String>,
    pub sha256: Option<String>,
}

impl VerifyOutcome {
    pub fn rejected(reason: &str) -> Self {
        Self {
            verdict: Verdict::Rejected { reason: reason.into() },
            class: RiskClass::Unknown,
            mime: None,
            blake3: None,
            sha256: None,
        }
    }
}

pub struct StreamVerifier {
    cfg: VerifyConfig,
    /// SHA-256 sólo sirve para la lista de bloqueo: sin lista, no se calcula.
    want_sha256: bool,
    ext: String,
    hasher: blake3::Hasher,
    sha256: Option<Sha256>,
    head: Vec<u8>,
    tail: Vec<u8>,
    tail_keep: usize,
    class: Option<RiskClass>,
    mime: Option<String>,
    bytes: u64,
}

impl StreamVerifier {
    /// `with_blocklist`: hay lista de bloqueo cargada (si no, nunca se calcula SHA-256,
    /// que en CPUs sin instrucciones SHA cuesta más que todo lo demás junto).
    pub fn new(file_name: &str, cfg: VerifyConfig, with_blocklist: bool) -> Self {
        let ext = Path::new(file_name)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        Self {
            ext,
            want_sha256: with_blocklist,
            hasher: blake3::Hasher::new(),
            sha256: None,
            head: Vec::with_capacity(cfg.head_bytes.min(64 * 1024)),
            tail: Vec::new(),
            tail_keep: cfg.tail_bytes,
            class: None,
            mime: None,
            bytes: 0,
            cfg,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.hasher.update(data);
        if self.head.len() < self.cfg.head_bytes {
            let take = (self.cfg.head_bytes - self.head.len()).min(data.len());
            self.head.extend_from_slice(&data[..take]);
        }
        // La clase se decide con el primer chunk: así SHA-256 cubre el archivo entero
        // cuando hace falta, y no se calcula nunca para texto o multimedia.
        if self.class.is_none() {
            let (class, mime) = classify(&self.head, &self.ext);
            self.class = Some(class);
            self.mime = mime;
            if class.is_risky() && self.want_sha256 {
                self.sha256 = Some(Sha256::new());
            }
            if matches!(class, RiskClass::Archive | RiskClass::Document) {
                self.tail_keep = self.cfg.tail_bytes.max(ARCHIVE_TAIL_BYTES);
            }
        }
        if let Some(s) = self.sha256.as_mut() {
            s.update(data);
        }
        let keep = self.tail_keep;
        if data.len() >= keep {
            self.tail.clear();
            self.tail.extend_from_slice(&data[data.len() - keep..]);
        } else {
            self.tail.extend_from_slice(data);
            if self.tail.len() > keep {
                self.tail.drain(..self.tail.len() - keep);
            }
        }
        self.bytes += data.len() as u64;
    }

    pub fn finish(
        self,
        expected_blake3_hex: &str,
        blocklist: Option<&HashBlocklist>,
        yara: Option<&YaraRules>,
    ) -> VerifyOutcome {
        let blake3 = self.hasher.finalize().to_hex().to_string();
        let class = self.class.unwrap_or(RiskClass::Text); // archivo vacío
        let sha = self.sha256.map(|s| <[u8; 32]>::from(s.finalize()));
        let mut out = VerifyOutcome {
            verdict: Verdict::Clean,
            class,
            mime: self.mime.clone(),
            blake3: Some(blake3.clone()),
            sha256: sha.map(|h| crate::crypto::to_hex_upper(&h)),
        };

        if !blake3.eq_ignore_ascii_case(expected_blake3_hex) {
            out.verdict = Verdict::Rejected { reason: "el hash global no coincide".into() };
            return out;
        }
        if let (Some(bl), Some(h)) = (blocklist, sha.as_ref()) {
            if bl.contains(h) {
                out.verdict = Verdict::Rejected { reason: "hash presente en la lista de bloqueo".into() };
                return out;
            }
        }

        let mut reasons = Vec::new();
        let ext = self.ext.as_str();
        let mime = self.mime.as_deref().unwrap_or("desconocido");
        match class {
            RiskClass::Executable if self.cfg.quarantine_executables => {
                reasons.push(format!("ejecutable nativo ({mime})"))
            }
            RiskClass::Script => reasons.push(format!("lanzador ejecutable por el sistema (.{ext})")),
            _ => {}
        }
        if self.cfg.quarantine_type_mismatch {
            if let Some(r) = type_mismatch(ext, class, mime) {
                reasons.push(r);
            }
        }
        if ext == "pdf" || mime == "application/pdf" {
            for m in [&b"/JavaScript"[..], b"/JS", b"/Launch", b"/OpenAction", b"/EmbeddedFile"] {
                if contains(&self.head, m) || contains(&self.tail, m) {
                    reasons.push(format!("PDF con {}", String::from_utf8_lossy(m)));
                }
            }
        }
        if matches!(class, RiskClass::Archive | RiskClass::Document) {
            // El directorio central de un ZIP está al final: basta con mirar la cola.
            match parse_zip_tail(&self.tail, self.bytes) {
                Some(zip) => reasons.extend(zip_reasons(&zip, self.bytes)),
                None => {
                    // No es ZIP o su directorio no cabe en la cola: búsqueda simple.
                    if contains(&self.tail, b"vbaProject.bin") {
                        reasons.push("documento Office con macros".into());
                    }
                    for bad in [&b".exe"[..], b".scr", b".bat", b".ps1", b".lnk", b".vbs", b".hta"] {
                        if contains(&self.tail, bad) {
                            reasons.push(format!("comprimido que contiene {}", String::from_utf8_lossy(bad)));
                            break;
                        }
                    }
                }
            }
        }
        // YARA sólo sobre clases de riesgo y sólo cabeza y cola (memoria y tiempo acotados).
        if let Some(y) = yara {
            if class.is_risky() {
                let mut hits = y.scan(&self.head);
                for h in y.scan(&self.tail) {
                    if !hits.contains(&h) {
                        hits.push(h);
                    }
                }
                reasons.extend(hits.into_iter().map(|r| format!("regla YARA: {r}")));
            }
        }
        if !reasons.is_empty() {
            out.verdict = Verdict::Suspicious { reasons };
        }
        out
    }
}

/// Reglas YARA compiladas una vez al arrancar.
#[cfg(feature = "yara")]
pub struct YaraRules {
    rules: yara_x::Rules,
    count: usize,
}

#[cfg(feature = "yara")]
impl YaraRules {
    /// Carga un .yar/.yara o todos los de una carpeta. Un archivo con errores no
    /// impide cargar los demás; los errores se devuelven para avisar.
    pub fn load(path: &Path) -> Result<(Self, Vec<String>), String> {
        let files: Vec<PathBuf> = if path.is_dir() {
            let mut v: Vec<PathBuf> = std::fs::read_dir(path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yar" | "yara")))
                .collect();
            v.sort();
            v
        } else {
            vec![path.to_path_buf()]
        };
        let mut compiler = yara_x::Compiler::new();
        let mut errors = Vec::new();
        let mut ok = 0;
        for f in &files {
            let src = match std::fs::read_to_string(f) {
                Ok(s) => s,
                Err(e) => {
                    errors.push(format!("{}: {e}", f.display()));
                    continue;
                }
            };
            match compiler.add_source(src.as_str()) {
                Ok(_) => ok += 1,
                Err(e) => errors.push(format!("{}: {e}", f.display())),
            }
        }
        if ok == 0 {
            return Err(if errors.is_empty() { format!("{}: sin reglas", path.display()) } else { errors.join("; ") });
        }
        let rules = compiler.build();
        let count = rules.iter().count();
        Ok((Self { rules, count }, errors))
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Nombres de las reglas que casan con `data` (máximo 2 s por escaneo).
    pub fn scan(&self, data: &[u8]) -> Vec<String> {
        if data.is_empty() {
            return Vec::new();
        }
        let mut scanner = yara_x::Scanner::new(&self.rules);
        scanner.set_timeout(std::time::Duration::from_secs(2));
        match scanner.scan(data) {
            Ok(res) => res.matching_rules().map(|r| r.identifier().to_string()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Sin la feature "yara" no hay motor: cargar reglas avisa de cómo activarlo.
#[cfg(not(feature = "yara"))]
pub struct YaraRules;

#[cfg(not(feature = "yara"))]
impl YaraRules {
    pub fn load(_path: &Path) -> Result<(Self, Vec<String>), String> {
        Err("este binario se compiló sin YARA-X (cargo build --features colabide-core/yara)".into())
    }
    pub fn len(&self) -> usize {
        0
    }
    pub fn is_empty(&self) -> bool {
        true
    }
    pub fn scan(&self, _data: &[u8]) -> Vec<String> {
        Vec::new()
    }
}

fn classify(head: &[u8], ext: &str) -> (RiskClass, Option<String>) {
    if AUTOEXEC_EXTS.contains(&ext) {
        return (RiskClass::Script, None);
    }
    if let Some(t) = infer::get(head) {
        let class = match t.matcher_type() {
            infer::MatcherType::App => RiskClass::Executable,
            infer::MatcherType::Archive => RiskClass::Archive,
            infer::MatcherType::Doc | infer::MatcherType::Book => RiskClass::Document,
            infer::MatcherType::Image
            | infer::MatcherType::Video
            | infer::MatcherType::Audio
            | infer::MatcherType::Font => RiskClass::Media,
            infer::MatcherType::Text => RiskClass::Text,
            _ => RiskClass::Unknown,
        };
        return (class, Some(t.mime_type().to_string()));
    }
    if looks_like_text(head) { (RiskClass::Text, None) } else { (RiskClass::Unknown, None) }
}

/// Sin NUL y UTF-8 válido salvo, quizá, un carácter cortado al final del bloque.
fn looks_like_text(head: &[u8]) -> bool {
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

fn type_mismatch(ext: &str, class: RiskClass, mime: &str) -> Option<String> {
    let claims_harmless = MEDIA_EXTS.contains(&ext) || DOC_EXTS.contains(&ext) || ext == "txt";
    let is_dangerous = matches!(class, RiskClass::Executable);
    let exe_named_innocent = claims_harmless && is_dangerous;
    // Un .exe que no es ejecutable no es peligroso en sí; sólo interesa lo contrario.
    let _ = EXEC_EXTS;
    exe_named_innocent.then(|| format!("la extensión .{ext} no coincide con el contenido real ({mime})"))
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

// ---------------- ZIP ----------------

#[derive(Debug, Default)]
pub struct ZipSummary {
    pub entries: usize,
    pub compressed: u64,
    pub uncompressed: u64,
    pub names: Vec<String>,
    pub zip64: bool,
}

fn u16le(b: &[u8], i: usize) -> Option<u64> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as u64)
}

fn u32le(b: &[u8], i: usize) -> Option<u64> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?) as u64)
}

/// Lee el directorio central de un ZIP a partir de la cola del archivo.
/// None si no hay ZIP o si su directorio no cabe en la cola guardada.
pub fn parse_zip_tail(tail: &[u8], file_len: u64) -> Option<ZipSummary> {
    const EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CDH: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    let last = tail.len().checked_sub(22)?;
    // El EOCD puede ir seguido de un comentario de hasta 64 KiB.
    let floor = last.saturating_sub(65_535);
    let eocd = (floor..=last).rev().find(|&i| tail[i..i + 4] == EOCD)?;
    let total = u16le(tail, eocd + 10)?;
    let cd_size = u32le(tail, eocd + 12)?;
    let cd_off = u32le(tail, eocd + 16)?;
    if total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF {
        return Some(ZipSummary { zip64: true, ..Default::default() });
    }
    let tail_start = file_len.checked_sub(tail.len() as u64)?;
    if cd_off < tail_start {
        return None;
    }
    let mut p = (cd_off - tail_start) as usize;
    let end = p.checked_add(cd_size as usize)?.min(eocd);
    let mut z = ZipSummary::default();
    while p + 46 <= end && tail[p..p + 4] == CDH {
        z.compressed += u32le(tail, p + 20)?;
        z.uncompressed += u32le(tail, p + 24)?;
        let (n, x, c) = (u16le(tail, p + 28)? as usize, u16le(tail, p + 30)? as usize, u16le(tail, p + 32)? as usize);
        if z.names.len() < 10_000 {
            z.names.push(String::from_utf8_lossy(tail.get(p + 46..p + 46 + n)?).into_owned());
        }
        z.entries += 1;
        p += 46 + n + x + c;
    }
    (z.entries > 0 || total == 0).then_some(z)
}

fn zip_reasons(z: &ZipSummary, file_len: u64) -> Vec<String> {
    let mut r = Vec::new();
    if z.zip64 {
        r.push("ZIP64 (no se puede revisar el contenido sin descomprimir)".into());
        return r;
    }
    let ratio = z.uncompressed / file_len.max(1);
    if z.uncompressed > 1024 * 1024 * 1024 && ratio > 100 {
        r.push(format!("posible bomba de compresión ({ratio}:1, {} MiB descomprimido)", z.uncompressed >> 20));
    }
    if z.names.iter().any(|n| n.starts_with('/') || n.starts_with('\\') || n.split(['/', '\\']).any(|s| s == "..")) {
        r.push("rutas peligrosas dentro del comprimido (zip slip)".into());
    }
    if z.names.iter().any(|n| n.ends_with("vbaProject.bin")) {
        r.push("documento Office con macros".into());
    }
    let bad: Vec<&str> = z
        .names
        .iter()
        .filter(|n| {
            let ext = n.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            n.contains('.') && DANGEROUS_IN_ARCHIVE.contains(&ext.as_str())
        })
        .map(String::as_str)
        .take(3)
        .collect();
    if !bad.is_empty() {
        r.push(format!("comprimido con ejecutables: {}", bad.join(", ")));
    }
    r
}

// ---------------- lista de bloqueo ----------------

/// Lista de bloqueo de SHA-256 en un archivo binario ordenado (32 bytes por
/// hash) proyectado en memoria con mmap: buscar es una búsqueda binaria y la
/// lista no ocupa RAM propia (sólo caché de páginas, que el SO libera).
/// Si se da un .txt (un hash hex por línea, formato MalwareBazaar), se
/// convierte una vez a <nombre>.bin y se reutiliza mientras no cambie.
pub struct HashBlocklist {
    map: Option<memmap2::Mmap>,
}

impl HashBlocklist {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let bin = if path.extension().is_some_and(|e| e == "bin") {
            path.to_path_buf()
        } else {
            let bin = path.with_extension("bin");
            let stale = match (std::fs::metadata(path)?.modified(), std::fs::metadata(&bin).and_then(|m| m.modified())) {
                (Ok(txt), Ok(b)) => b < txt,
                _ => true,
            };
            if stale {
                build_bin(path, &bin)?;
            }
            bin
        };
        let f = std::fs::File::open(&bin)?;
        let len = f.metadata()?.len();
        if len % 32 != 0 {
            return Err(std::io::Error::other("lista de bloqueo binaria corrupta"));
        }
        // Seguridad del mmap: el archivo es nuestro y se reemplaza con rename, no in situ.
        let map = if len == 0 { None } else { Some(unsafe { memmap2::Mmap::map(&f)? }) };
        Ok(Self { map })
    }

    pub fn contains(&self, h: &[u8; 32]) -> bool {
        let Some(m) = &self.map else { return false };
        let (mut lo, mut hi) = (0usize, m.len() / 32);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match m[mid * 32..mid * 32 + 32].cmp(&h[..]) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }

    pub fn len(&self) -> usize {
        self.map.as_ref().map_or(0, |m| m.len() / 32)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn build_bin(txt: &Path, bin: &Path) -> std::io::Result<()> {
    let text = std::fs::read_to_string(txt)?;
    let mut hashes: Vec<[u8; 32]> = text
        .lines()
        .map(str::trim)
        .filter(|l| l.len() == 64 && !l.starts_with('#'))
        .filter_map(|l| crate::crypto::from_hex(l)?.try_into().ok())
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    let tmp = bin.with_extension("bin.tmp");
    std::fs::write(&tmp, hashes.concat())?;
    std::fs::rename(tmp, bin)
}

/// Verifica un archivo ya en disco con las mismas heurísticas que un archivo recibido
/// (p. ej. una extensión descargada en .zip antes de instalarla). Sin lista de bloqueo ni YARA.
pub fn verify_path(path: &Path, cfg: &VerifyConfig) -> Result<VerifyOutcome, String> {
    use std::io::Read;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("archivo");
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut v = StreamVerifier::new(name, cfg.clone(), false);
    let mut own = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        own.update(&buf[..n]);
        v.update(&buf[..n]);
    }
    Ok(v.finish(&own.finalize().to_hex(), None, None))
}

#[cfg(test)]
mod tests {

    #[cfg(feature = "yara")]
    #[test]
    fn yara_sobre_archivos_de_riesgo() {
        let dir = std::env::temp_dir().join(format!("colabide-yara-{}", crate::crypto::random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.yar"), "rule Marca_Prueba { strings: $a = \"COLABIDE-EICAR\" condition: $a }").unwrap();
        std::fs::write(dir.join("roto.yar"), "rule { esto no compila").unwrap();
        let (rules, errors) = YaraRules::load(&dir).unwrap();
        assert_eq!((rules.len(), errors.len()), (1, 1), "la regla rota no impide cargar la buena");
        // Ejecutable (cabecera ELF) con la marca ⇒ sospechoso por la regla
        let mut data = b"\x7fELF\x02\x01\x01".to_vec();
        data.extend_from_slice(&[0u8; 100]);
        data.extend_from_slice(b"xx COLABIDE-EICAR xx");
        let mut v = StreamVerifier::new("prog", VerifyConfig::default(), false);
        v.update(&data);
        let out = v.finish(&blake3::hash(&data).to_hex(), None, Some(&rules));
        match out.verdict {
            Verdict::Suspicious { reasons } => assert!(reasons.iter().any(|r| r == "regla YARA: Marca_Prueba"), "{reasons:?}"),
            other => panic!("esperaba sospechoso: {other:?}"),
        }
        // Texto: no es de riesgo, no se escanea
        let txt = b"hola COLABIDE-EICAR".to_vec();
        let mut v = StreamVerifier::new("nota.txt", VerifyConfig::default(), false);
        v.update(&txt);
        assert!(matches!(v.finish(&blake3::hash(&txt).to_hex(), None, Some(&rules)).verdict, Verdict::Clean));
        let _ = std::fs::remove_dir_all(dir);
    }
    use super::*;

    fn run(name: &str, data: &[u8]) -> VerifyOutcome {
        let mut v = StreamVerifier::new(name, VerifyConfig::default(), false);
        v.update(data);
        let h = blake3::hash(data).to_hex().to_string();
        v.finish(&h, None, None)
    }

    #[test]
    fn codigo_fuente_es_limpio() {
        let o = run("main.rs", b"fn main() { println!(\"hola\"); }\n");
        assert_eq!(o.verdict, Verdict::Clean);
        assert_eq!(o.class, RiskClass::Text);
        assert!(o.sha256.is_none(), "no se calcula SHA-256 para texto");
    }

    #[test]
    fn elf_disfrazado_de_png_va_a_cuarentena() {
        let mut elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
        elf.resize(256, 0);
        assert!(matches!(run("foto.png", &elf).verdict, Verdict::Suspicious { .. }));
    }

    #[test]
    fn hash_global_incorrecto_se_rechaza() {
        let mut v = StreamVerifier::new("a.txt", VerifyConfig::default(), false);
        v.update(b"hola");
        assert!(matches!(v.finish("00", None, None).verdict, Verdict::Rejected { .. }));
    }

    /// ZIP mínimo: sólo directorio central + EOCD (es lo único que se analiza).
    fn fake_zip(entries: &[(&str, u32, u32)]) -> Vec<u8> {
        let mut cd = Vec::new();
        for (name, c, u) in entries {
            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&[0u8; 16]);
            cd.extend_from_slice(&c.to_le_bytes());
            cd.extend_from_slice(&u.to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0u8; 16]); // extra, comentario, disco, atributos, offset
            cd.extend_from_slice(name.as_bytes());
        }
        let mut z = vec![0x50, 0x4b, 0x03, 0x04]; // cabecera local para que infer lo vea como ZIP
        z.extend_from_slice(&[0u8; 26]);
        let off = z.len() as u32;
        z.extend_from_slice(&cd);
        z.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0]);
        z.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        z.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        z.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        z.extend_from_slice(&off.to_le_bytes());
        z.extend_from_slice(&[0, 0]);
        z
    }

    #[test]
    fn zip_normal_es_limpio() {
        let z = fake_zip(&[("src/main.rs", 100, 300), ("README.md", 50, 120)]);
        let summary = parse_zip_tail(&z, z.len() as u64).unwrap();
        assert_eq!(summary.entries, 2);
        assert_eq!(run("proyecto.zip", &z).verdict, Verdict::Clean);
    }

    #[test]
    fn zip_con_ejecutable_o_zip_slip_es_sospechoso() {
        let z = fake_zip(&[("factura.pdf.exe", 10, 10)]);
        assert!(matches!(run("facturas.zip", &z).verdict, Verdict::Suspicious { .. }));
        let z = fake_zip(&[("../../.bashrc", 10, 10)]);
        assert!(matches!(run("a.zip", &z).verdict, Verdict::Suspicious { .. }));
    }

    #[test]
    fn bomba_de_compresion() {
        let z = fake_zip(&[("a", 1000, u32::MAX - 1), ("b", 1000, u32::MAX - 1)]);
        match run("x.zip", &z).verdict {
            Verdict::Suspicious { reasons } => assert!(reasons.iter().any(|r| r.contains("bomba"))),
            v => panic!("esperaba sospechoso, fue {v:?}"),
        }
    }

    #[test]
    fn lista_de_bloqueo_con_mmap() {
        let dir = std::env::temp_dir().join(format!("colabide-test-{}", crate::crypto::random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = Sha256::digest(b"malo");
        let txt = dir.join("lista.txt");
        std::fs::write(&txt, format!("# comentario\n{}\n{}\n", crate::crypto::to_hex_upper(&bad), "AB".repeat(32))).unwrap();
        let bl = HashBlocklist::load(&txt).unwrap();
        assert_eq!(bl.len(), 2);
        assert!(bl.contains(&bad.into()));
        assert!(!bl.contains(&Sha256::digest(b"bueno").into()));
        // Un ejecutable cuyo SHA-256 está en la lista se rechaza.
        let mut elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
        elf.resize(64, 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&txt, crate::crypto::to_hex_upper(&Sha256::digest(&elf))).unwrap();
        let bl = HashBlocklist::load(&txt).unwrap();
        let mut v = StreamVerifier::new("prog", VerifyConfig::default(), true);
        v.update(&elf);
        let out = v.finish(&blake3::hash(&elf).to_hex(), Some(&bl), None);
        assert!(matches!(out.verdict, Verdict::Rejected { .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pdf_con_javascript_es_sospechoso() {
        let o = run("doc.pdf", b"%PDF-1.7\n1 0 obj << /OpenAction 2 0 R /JS (app.alert(1)) >>");
        assert!(matches!(o.verdict, Verdict::Suspicious { .. }));
    }
}
