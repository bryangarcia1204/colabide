# Modelo de seguridad

## Enlazado

- Cada instancia genera un certificado autofirmado (rcgen) guardado en
  `~/.colabide/<instancia>/identity.{crt,key}.der` (clave en 0600).
- Identidad = **SHA-256 del DER del certificado en hex mayúsculas** (mismo formato que LocalSend).
- El cliente sólo acepta el certificado con la huella esperada (pinning en
  `transport.rs::PinnedVerifier`). La huella se confirma a mano la primera vez.
- **mTLS obligatorio** (como LocalSend): el servidor exige certificado de cliente y la
  prueba de posesión de su clave en el handshake. La huella del cliente sale del
  certificado, nunca de lo que diga la petición, y cada chunk y cada `finish` deben
  venir de la misma huella que hizo `init`.
- Los anuncios multicast no están autenticados: sólo sirven para descubrir; la
  identidad se comprueba siempre en TLS.

## Permisos

Bits por invitado (`go/colabide-go/session/room.go`): `read`, `write`, `execute`,
`terminal`, `git.commit`, `git.push`, `git.pull`, `chat`, `audio`, `video`,
`file.send`, `file.receive`. Por defecto: `read`, `chat`, `file.send` y `file.receive`.

- **Unirse a una sala**: el invitado pide entrar por mTLS (`POST /room/join`). El core
  pregunta a Go; si la sala no admite automáticamente, la solicitud espera (hasta 2 min)
  a que el anfitrión la acepte o rechace en la UI o con `colabide room approve`.
- **Política firmada**: al admitir, el anfitrión firma con su clave **Ed25519** (en el
  core, con ring) una política por invitado: sala, huella del anfitrión, huella del
  invitado, permisos, versión, emisión y caducidad (30 días). Se firma el JSON exacto
  que viaja, así que no hace falta canonicalizar.
- El invitado verifica firma, anfitrión, destinatario y caducidad. La clave pública del
  anfitrión se acepta la primera vez porque llega por el canal mTLS fijado por huella
  (TOFU); después, una política firmada con otra clave se rechaza.
- **Quien aplica los permisos es el anfitrión**, con su estado en memoria: la política
  firmada sirve para que el invitado sepa qué puede hacer, no para que el anfitrión se fíe.
- **Revocación en caliente**: `room.set_perms` o `room.kick` suben la versión, firman y
  empujan la política nueva al invitado (`POST /room/policy`). El anfitrión la aplica al
  instante aunque el envío falle. El invitado ignora versiones antiguas o repetidas y
  políticas que no vengan de su anfitrión.
- **Archivos entrantes**: el core pregunta a Go por cada `init`. Se aceptan sólo de
  invitados con `file.send` (si eres anfitrión) o de tu anfitrión si tienes
  `file.receive` (si eres invitado). Cualquier otro par recibe un rechazo con motivo.
- **Auditoría**: `~/.colabide/<instancia>/audit.log` (JSON Lines, sólo se añade): altas,
  rechazos, cambios de permisos, expulsiones, decisiones sobre archivos, cuarentena.
- Clonado opcional: la copia local del invitado sigue sujeta a la política para todo
  lo que pase por ColabIDE (sync, git remoto vía tokens del anfitrión). Lo que el
  invitado haga fuera de ColabIDE con su copia no se puede controlar técnicamente; se
  documenta así en la UI.

## Archivos recibidos

Verificación en streaming en lugar de antivirus residente: ver
[file-verification.md](file-verification.md). Además:

- Nombres saneados (sin rutas, controles ni puntos iniciales) y sin sobrescribir.
- Nada recibido queda ejecutable (0644).
- Tokens de transferencia de 128 bits comparados en tiempo constante.
- La respuesta de `finish` no revela rutas locales del receptor.

## Ejecución de comandos (Fase 8)

Sólo con permiso `execute` o `terminal` explícito. En Linux: landlock (sistema de
archivos limitado a la carpeta del proyecto) + seccomp; contenedor si está disponible. Todo
comando queda en un log de auditoría.

## Extensiones (Fase 5)

- El código de las extensiones corre en WASM con wasmi (intérprete, sin JIT): sin red, sin
  disco, sin reloj ni procesos. Sólo puede importar `colabide.log`, `colabide.list_files` y
  `colabide.read_file`; cualquier otra importación hace fallar la carga.
- Con el permiso `project` puede listar y leer (nunca escribir) archivos del proyecto de la sala,
  por ruta relativa normalizada (sin `..`), con los permisos de sala del usuario: un invitado lee
  a través del anfitrión, que exige `read`. Máximo 256 lecturas y 64 MiB por ejecución. Sin el
  permiso, esas llamadas devuelven -1.
- Límites por ejecución: 200 M instrucciones (fuel), 64 MiB de memoria, una instancia; respuesta
  máxima 16 MiB. Corre en un hilo aparte: no bloquea al core ni a la UI.
- Permisos declarados en `extension.toml` y visibles en Ajustes: `read` (recibe el texto del
  documento activo) y `write` (puede proponer cambios). Sin `write`, el core rechaza la respuesta
  si trae cambios; los cambios se comprueban (ordenados, sin solaparse, dentro del texto).
- Las extensiones son de cada usuario y no viajan por la sala. Sus cambios los aplica la UI como
  ediciones normales de ese usuario, así que en una sala valen sus permisos (`write` del anfitrión).
- Al instalar: manifiesto y módulo validados antes de copiar nada, rutas internas sin `..` ni
  absolutas, sin enlaces simbólicos, máximo 32 MiB; se copia a una carpeta temporal y se cambia
  de nombre al final. Las consultas `highlights.scm` sólo colorean (si no compilan, se ignoran).
- Lo declarativo no ejecuta nada, salvo el servidor de lenguaje que declare una extensión: ése es
  un programa del sistema, como los de settings.json (que tienen prioridad). Se muestra en Ajustes
  como "servidor de lenguaje" y su origen ("extensión <id>") en el estado de los servidores.

## Internet (iroh, Fase 7.1)

- iroh es sólo el transporte: dentro de cada stream QUIC va el mismo TLS con certificado de
  cliente y huella fijada que en la LAN. Quien no tenga la clave del par no pasa el mTLS aunque
  llegue al túnel; el relay (n0 o propio) ve datos cifrados dos veces.
- El id iroh sólo sirve para encaminar; la identidad sigue siendo la huella. El anfitrión aprueba
  la entrada y da permisos igual que en la LAN.
- La clave iroh vive en `<datos>/iroh.key` con permisos 0600. El endpoint no arranca hasta que se
  crea una invitación por internet o se usa una dirección `iroh:`.
- El reenvío local (127.0.0.1, puerto aleatorio) lo puede abrir cualquier proceso del equipo, pero
  sin la clave TLS del usuario no consigue nada.
- La invitación lleva las IPs de la LAN y la dirección iroh del anfitrión: compártela sólo con
  quien quieras dejar llamar a la puerta (entrar sigue requiriendo tu aprobación).
