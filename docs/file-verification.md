# Verificación de archivos sin ClamAV

## Por qué no ClamAV como paso obligatorio

- **Memoria**: `clamd` carga la base de firmas entera en RAM (del orden de 1 GB con las
  bases oficiales). Sólo eso ya rompe el objetivo de <200 MB en reposo.
- **Disco**: `clamscan` sin demonio recarga las firmas en cada archivo (decenas de
  segundos). Con `clamd`, el archivo se escanea **después** de escribirlo, así que se
  lee dos veces. En un HDD esa segunda lectura compite con la escritura y hunde la
  velocidad.
- **Actualizaciones**: `freshclam` descarga cientos de MB, mala idea con conexiones lentas.
- **Encaje**: en un IDE casi todo lo que viaja es texto (código fuente). Para eso un
  antivirus de firmas apenas sirve y cuesta lo mismo.

## Propuesta: verificación en streaming por capas

Todo ocurre **mientras llegan los chunks**, en el mismo pase en que se escriben a disco.
No hay segunda lectura ni proceso residente. Implementado en
`crates/colabide-core/src/verify.rs` y `files.rs`.

| Capa | Qué hace | Coste |
|---|---|---|
| 1. Integridad | BLAKE3 por chunk (cabecera `x-chunk-blake3`) y BLAKE3 global al final | Muy bajo: BLAKE3 es más rápido que SHA-256 y usa SIMD |
| 2. Tipo real | Magic bytes del **primer chunk** (crate `infer`), se compara con la extensión | Nulo: una vez por archivo |
| 3. Clase de riesgo | Texto, multimedia, documento, comprimido, ejecutable, lanzador | Nulo |
| 4. Lista de bloqueo | SHA-256 **sólo si hay lista cargada y la clase es de riesgo**, contra una lista local (p. ej. el volcado de MalwareBazaar) en un archivo ordenado con mmap | Cero sin lista, y cero para texto y multimedia |
| 5. Heurísticas | Cabeza y cola: PDF con `/JavaScript`, `/Launch`, `/OpenAction`; ELF/PE con extensión de imagen. En ZIP (y docx/xlsx…) se **lee el directorio central** de la cola (1 MiB): ejecutables dentro, rutas `..` o absolutas (zip slip), macros (`vbaProject.bin`), bombas de compresión (>1 GiB y >100:1) y ZIP64 | Memoria fija: 128 KiB por transferencia, 1 MiB para comprimidos |
| 6. Contención | Nunca se marca como ejecutable (0644), lo dudoso va a cuarentena con un `rename`, el anfitrión decide | Nulo |

El veredicto es **Clean** (se mueve a descargas), **Suspicious** (a cuarentena, avisa
al anfitrión) o **Rejected** (se borra: hash roto o en la lista de bloqueo).

### Por qué esto rinde bien en un PC modesto con HDD

- **Una sola escritura secuencial y ninguna relectura.** El emisor también lee una sola
  vez: el hash global viaja en `finish`, no en `init`, así que no hace falta leer el
  archivo antes de enviarlo.
- **Un `fsync` por archivo**, no por chunk.
- **Parciales y cuarentena viven en la carpeta de descargas**, así que aceptar o aislar
  un archivo es un `rename` (instantáneo) y no una copia.
- **Decidir en el primer chunk** evita calcular SHA-256 para la mayoría de archivos.
- **Memoria acotada**: cabeza y cola fijas, sin cargar el archivo.
- La lista de bloqueo es un **archivo binario ordenado proyectado con mmap**: millones
  de hashes no ocupan RAM propia. Un `.txt` se convierte a `.bin` una vez.

### Lo que NO detecta (y cómo se compensa)

No detecta malware nuevo o polimórfico que no esté en la lista y no dispare ninguna
heurística. Se compensa con contención: nada recibido es ejecutable, los ejecutables y
lanzadores van a cuarentena por defecto, los pares están autenticados por huella TLS
(se sabe quién lo mandó) y cada transferencia queda en el log de auditoría.

### Opcionales, nunca en el camino crítico

- **YARA-X** (motor YARA en Rust puro): sólo para clases de riesgo y sólo sobre cabeza
  y cola (hecho, feature `yara` del core: `COLABIDE_YARA=1 scripts/dev.sh` o
  `cargo build --release -p colabide-core --features yara`). Reglas: un `.yar` o una carpeta de
  `.yar/.yara` en `~/.colabide/yara/`, en `-yara` o en `yara_rules` de settings.json; un archivo
  de reglas roto se salta con aviso. Escaneo con límite de 2 s; una coincidencia añade
  "regla YARA: <nombre>" a los motivos y manda el archivo a cuarentena. Sin la feature, el
  binario no incluye wasmtime (más ligero) y avisa si se configuran reglas.
- **ClamAV bajo demanda** (hecho): botón "ClamAV" en la cuarentena de la UI o
  `colabide quarantine scan <nombre>`. Usa `clamdscan` si el demonio está activo o
  `clamscan` si no. Si no está instalado, lo dice; nunca bloquea transferencias.
- **Consulta de reputación online** (MalwareBazaar o VirusTotal por hash): desactivada
  por defecto porque filtra a un tercero qué archivos se intercambian. Sólo enviaría el
  hash, nunca el archivo, y requeriría opt-in del anfitrión.

### Configuración (`CoreConfig.verify`)

```json
{
  "head_bytes": 65536,
  "tail_bytes": 65536,
  "quarantine_executables": true,
  "quarantine_type_mismatch": true,
  "blocklist_path": "~/.colabide/blocklist-sha256.txt"
}
```

### Transferencias en paralelo (hecho en la Fase 3)

- El emisor mantiene **4 chunks en vuelo** (`send_window`) mientras lee el archivo una
  sola vez; con 150 ms de RTT, un único chunk en vuelo limitaría a ~7 MB/s.
- El receptor verifica cada chunk con su BLAKE3, guarda en memoria como mucho 8 chunks
  adelantados y **escribe siempre en orden**: escritura secuencial pura y la verificación
  global sigue en el mismo pase.
- Los chunks son idempotentes (un reintento no duplica nada) y el emisor reintenta con
  espera exponencial ante cortes, 5xx o 429.
- Espacio reservado con `posix_fallocate` antes de escribir.

Medido en un i5-4310M (2014, sin instrucciones SHA) con SSD SATA, LUKS y btrfs con zstd,
emisor y receptor en la misma máquina: **128 MiB en 1,06 s a disco y 0,62 s a RAM**, unos
0,7 s de CPU por extremo. Antes de no calcular SHA-256 sin lista, la prueba completa tardaba el doble.

Se descartó Bao (árbol BLAKE3 verificable) para no añadir dependencias: los hashes por
chunk más la reordenación dan las mismas garantías para este caso. La reanudación tras
reiniciar el programa sí queda pendiente.

## Reanudación tras un reinicio

Cada 32 MiB el receptor hace un `fdatasync` y guarda `<id>.json` (emisor, archivo, bytes
seguros) junto al `.part`. Si se reinicia cualquiera de los dos, el siguiente `init` del
mismo emisor con el mismo archivo (nombre, tamaño y tamaño de chunk) continúa desde ese
punto: el receptor relee sólo lo ya recibido para rehacer el hash y la verificación, y el
emisor lee su parte localmente sin reenviarla. El permiso se vuelve a comprobar al reanudar.
Coste: un fdatasync cada 32 MiB (despreciable incluso en HDD). Los parciales con más de
7 días se borran al arrancar.

Medido: 512 MiB, `kill -9` al receptor al 48 %, rearranque y reenvío: continuó desde
203 MB y terminó en 3,1 s, íntegro y sin parciales sobrantes.
