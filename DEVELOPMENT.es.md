# Notas de desarrollo

[English](DEVELOPMENT.md) | Español

El uso está en [README.es.md](README.es.md); este archivo cubre lo que necesitas para modificar el plugin.

## Preparación

Las herramientas de compilación están fijadas en `mise.toml`: Rust, `protoc` (necesario para el script de compilación de all-smi), la release de all-smi que proporciona `liball_smi_amd.so`, `cargo-about` para el aviso de licencias de terceros y `uv` para los scripts de la vista previa. `publish` también necesita `git`, `curl`, `jq` y `cosign`, del sistema.

```sh
mise install            # Rust, protoc, all-smi, cargo-about, uv
mise run build          # compila bin/engine y copia bin/liball_smi_amd.so a su lado
mise run test           # los tests del motor
mise run licenses       # regenera licenses/THIRD-PARTY.txt (tras cambiar dependencias)
mise run snapshot       # imprime una instantánea (bin/run-engine --once)
mise run validate       # omarchy plugin validate .
mise run preview        # regenera preview.png a partir de assets/presentation.pptx
mise run publish        # etiqueta la versión de manifest.json, sube la etiqueta a Forgejo, espera su GitHub Release y luego sube main
mise run publish -- v1.2.0   # lo mismo, tras fijar esa versión en manifest.json
```

- Cargo compila en `~/.cache/battle-station-engine/target`, fuera de la carpeta del plugin, porque Omarchy recarga un plugin cada vez que cambia un archivo dentro de él.
- En `dev`, `bin/` solo versiona `run-engine`. Omarchy instala los plugins con un simple `git clone` de `main` y nunca compila, así que `main` lleva el motor de su versión en `bin/`, commiteado por `publish.sh` a partir de la GitHub Release verificada de esa versión (ver [Binarios y releases](#binarios-y-releases)). `mise run build` escribe `bin/engine`, `bin/liball_smi_amd.so` y `bin/engine.version` (la versión del manifest), que git ignora; `bin/run-engine` ejecuta esa compilación mientras coincida con la versión del manifest. Úsalo para pruebas, o para otras arquitecturas (p. ej. aarch64), donde se ejecuta una vez en la carpeta del plugin.
- Haz commit de `app/Cargo.lock`, y de `licenses/THIRD-PARTY.txt` tras `mise run licenses`, cuando cambien las dependencias.
- El crate all-smi (`app/Cargo.toml`) y la herramienta all-smi de `mise.toml` deben estar en la misma versión: el motor carga la biblioteca complementaria a través de una ABI versionada.
- El JSON que imprime el motor es el contrato con el QML (`EngineHub.qml` → `BarWidget.qml` / `Panel.qml`); mantén su forma al cambiar el motor.
- `mise run preview` ejecuta `scripts/make-preview.py` mediante `uv`, que instala su Pillow fijado en un entorno aislado, y dibuja la primera diapositiva de `assets/presentation.pptx` (1920×1080 pt) como `preview.png` a 2400×1350, la imagen que muestran el README y el marketplace de plugins. La diapositiva usa un fondo liso `#150a1b`, JetBrains Mono en todo y el amarillo (`#d4a600`) de la retícula y el eslogan. Sus piezas están en `assets/` junto a sus fuentes: la retícula, el título y el eslogan (`battlestation-icon/title/subtitle.svg/png`); la lista de cinco características en el formato de Mission, un rombo amarillo, el nombre en blanco y una línea gris debajo (`features/feature-*.svg/png`); una fila de pie con la etiqueta `Compatible with:` y una píldora con borde amarillo por runtime (`features/compatible-with`, `pills/pill-*`) y, alineada a la derecha con los paneles, la etiqueta `Works with:` con la muestra de color y el nombre de cada marca de GPU (`features/works-with`, `features/brand-*`); y en `preview/` la tira de la barra sobre cada panel más las capturas, tomadas en HDMI-A-1 a su escala de 1.33: `panel-with-runtimes.png` (el panel en vivo), `panel-without-runtimes.png` (`screenshots/without-runtimes.png` con la cabecera actual) y `card-batteryproxy.png` (la tarjeta de BatteryProxy de Ajustes, recortada a su propio borde); ambos paneles están en su marco amarillo. `scripts/make-slide-assets.py` (`uv run --script scripts/make-slide-assets.py`, necesita JetBrains Mono y `rsvg-convert`) escribe las piezas dibujadas como SVG con el texto convertido en trazos más un PNG a tamaño de diapositiva, con los textos y colores al principio del script. Edita la presentación, no las imágenes, y regenera la vista previa.

## Detalles del motor

- **Las herramientas puntuales de llama.cpp** (`llama-tts`, `llama-cli`, `llama-mtmd-cli`, ...) cuentan como llama.cpp mientras se ejecutan. No tienen API HTTP, así que muestran modelo, VRAM, CPU, RAM y el programa padre, pero no los búferes de contexto ni de salida.
- **Memoria desalojada (AMD).** La VRAM que el driver movió a la RAM del sistema se lee del `fdinfo` de DRM (`amd-requested-vram` menos `drm-resident-vram`) y se muestra como el `!` de la barra; otros drivers no la exponen.
- **Búferes de contexto y salida.** llama.cpp: tokens de `/slots`, con el tamaño de la caché KV proyectado una vez por carga de modelo mediante `llama-fit-params` (solo CPU). vLLM: llenado de la caché KV desde `/metrics`, sin límite de salida. Ollama y LM Studio: solo el tamaño de contexto configurado.
- **Si está instalado o no** se comprueba aproximadamente una vez por minuto (comando en el `PATH`, unidad de systemd o `~/.lmstudio`), así un runtime que nunca se instaló muestra _no instalado_ en lugar de _detenido_.
- **Portátiles híbridos** (dos adaptadores de pantalla en `/sys/class/drm` más un chasis portátil o una batería, leído solo de sysfs, nunca de la GPU): el motor valida los runtimes una vez (la comprobación anterior más una configuración legible: los valores por defecto de `app/runtimes/<id>.toml`, `llama.toml` para llama.cpp, con el `$XDG_CONFIG_HOME/battlestation/runtimes/<id>.toml` opcional del usuario (por defecto `~/.config`) superpuesto clave por clave; el archivo del usuario solo contiene lo que cambia, así las actualizaciones del plugin siguen llegando al resto), guarda el resultado en `$XDG_STATE_HOME/battlestation/engines.json` (por defecto `~/.local/state`) y deja de reescanear. Con BatteryProxy activado (Ajustes) hace lo mismo en cualquier equipo. El botón Actualizar del panel, junto a RUNTIMES (MOTORES en español), aparece en ambos casos; escribe `refresh` en la stdin del motor y el motor vuelve a validar. La instantánea incluye `hybrid`, `cached` (híbrido o BatteryProxy) y `validated` (tiempo Unix). `BATTLESTATION_HYBRID=1|0` fuerza la detección y `BATTLESTATION_CONFIG_DIR` apunta a otra carpeta de valores por defecto.
- **Servicios de usuario tomados.** Cuando arranca `engine proxy` y el proceso del puerto upstream de un runtime vive en una unidad de usuario (cgroup `user@UID.service/.../X.service`, un archivo de unidad real que está `enabled` o `disabled`) y el `[lifecycle] mode` del runtime es `child`, `app/src/units.rs` registra la unidad y si estaba habilitada y activa en `$XDG_STATE_HOME/battlestation/units.json` (antes de tocarla), ejecuta `systemctl --user disable` y `stop`, y el runtime se comporta como `systemd-user` con esa unidad (el TOML del usuario nunca se escribe). Los servicios del sistema (`system.slice`), los scopes y las unidades transitorias o estáticas nunca se toman, y no hay sudo. SIGUSR1 (enviado por `stop_running`, es decir, al desactivar BatteryProxy en Ajustes, o por `engine restore`) hace que el proxy devuelva las unidades (las habilita si estaban habilitadas, las arranca o detiene según corresponda) y borre el archivo; sin ningún proxy en marcha, el motor hace lo mismo a partir del archivo. SIGTERM (reinicio de la barra, el motor de otro widget) las deja tomadas y no las detiene al salir; el siguiente `engine proxy` lee el archivo, las mantiene deshabilitadas y continúa, así un proxy muerto nunca deja una unidad abandonada para siempre.
- **Desacoplar** ejecuta `scripts/free-gpu.sh`; solo toca unidades de systemd de usuario, nunca de root.

## Ajustes e idiomas

Las traducciones están en `lang/`. Si no se elige ninguno, el idioma sigue la distribución de teclado de Hyprland, luego `LC_ALL` / `LC_MESSAGES` / `LANG` y, por último, inglés.

Los ajustes se guardan en la entrada del widget en `~/.config/omarchy/shell.json`: `language`, `gpu` y `showCpu` / `showRam` / `showLoad` / `showModels` (solo se guardan como `false`; el valor por defecto elimina la clave).

## Binarios y releases

El motor no está en git en `dev`; en `main` sí, añadido por `publish.sh` desde la Release. Una versión es una sola cosa: `manifest.json` contiene el número, la etiqueta `vX.Y.Z` apunta al commit con ese número y [`release.yml`](.github/workflows/release.yml) compila el motor exactamente a partir de ese commit cuando la etiqueta llega a GitHub. Su job de compilación (token de solo lectura, sin secretos) comprueba que la etiqueta sea igual a la `version` de `manifest.json` (`app/Cargo.toml` mantiene su propia versión), compila `engine` y `liball_smi_amd.so`, ejecuta los tests y escribe `SHA256SUMS`; un segundo job que nunca hace checkout del código del repositorio atesta ambos archivos con la procedencia de compilación de GitHub y publica la Release `vX.Y.Z` con `engine`, `liball_smi_amd.so`, `SHA256SUMS` y `provenance.sigstore.json`. GitHub no hace commit de nada de vuelta a ninguna rama.

`EngineHub.qml` ejecuta `sh bin/run-engine`, que:

1. ejecuta `bin/engine` si `bin/engine.version` indica la versión del manifest (el motor que vino con `main`, una Release descargada antes, o un `mise run build` local). Este es el camino normal: un plugin instalado no descarga nada;
2. si no, descarga los cuatro assets de `https://github.com/vk2r/battle-station/releases/download/vX.Y.Z/` (solo HTTPS, con timeouts y un límite de tamaño), exige que coincidan ambas sumas de verificación **y** que la atestación de compilación de ambos archivos sea válida para `vk2r/battle-station` y `release.yml@refs/tags/vX.Y.Z` (comprobado con `cosign verify-blob-attestation`, así que `cosign` debe estar instalado). Solo entonces instala `bin/engine` y `bin/liball_smi_amd.so`, escribe `bin/engine.version` y lo ejecuta.

El motor se queda en `bin/engine`: encuentra `app/runtimes` a partir de su propia ruta, BatteryProxy lo reconoce por ese nombre y all-smi carga `liball_smi_amd.so` desde su lado. Sin red, o si falla una comprobación, no ejecuta ningún motor: imprime `{"error":"engine_unavailable","version":"X.Y.Z","reason":"..."}`, sale con código 3 y el hub lo vuelve a intentar al cabo de un minuto. Nunca ejecuta un motor de otra versión. Las sumas de verificación vienen de la misma Release que los archivos, así que solo prueban que la descarga está íntegra, no quién la compiló; eso lo prueba la atestación, por lo que sin `cosign` el lanzador falla de forma cerrada. La única forma de saltárselo es `BATTLESTATION_SKIP_ATTESTATION=1` en el entorno del motor, que acepta solo las sumas de verificación y avisa en cada ejecución. `BATTLESTATION_REPO` y `BATTLESTATION_RELEASE_BASE` (que admite `file://`) existen para los tests y solo cuentan con `BATTLESTATION_TEST=1`. `sh bin/run-engine --verify-only DIR` descarga y verifica una Release en un directorio vacío con las mismas comprobaciones (y sin excepción posible), sin instalar ni ejecutar nada; `publish.sh` lo usa.

Ramas: el trabajo diario va en `dev`; `main` solo avanza con versiones publicadas y siempre apunta al **commit del motor** de una etiqueta: el commit de release etiquetado más un commit `📦 engine vX.Y.Z` que añade `bin/engine`, `bin/liball_smi_amd.so`, `bin/engine.version`, `bin/SHA256SUMS` y `bin/provenance.sigstore.json` (un motor no puede estar dentro del commit del que se compila, así que la etiqueta queda un commit atrás). `omarchy plugin update` hace pull de `main`, así la interfaz y el motor llegan juntos, en la misma versión, y el plugin no escribe nada en su propia carpeta.

Publica con `mise run publish` (`scripts/publish.sh`), en `dev` con el árbol limpio; `mise run publish -- v1.2.0` primero fija esa versión en `manifest.json` y hace commit. Solo escribe en Forgejo; de GitHub solo lee. Forgejo tiene un push mirror hacia GitHub (filtro de ramas `main`, así `dev` solo existe en Forgejo; las etiquetas siempre se suben). `main` nunca recibe los commits de `dev`: el script crea un **commit de release** con el árbol de `dev` menos las rutas exclusivas de desarrollo (`PUBLISH_DEV_ONLY`, por defecto `scripts/publish.sh` y `development`), con el mensaje `🔖 vX.Y.Z`, cuyo padre es el `main` de Forgejo. Después:

1. crea la etiqueta anotada `vX.Y.Z` sobre el commit de release y sube **solo la etiqueta** a Forgejo (`main` se queda donde estaba, así el mirror no puede llevar un `main` cuyo motor no existe);
2. espera a la Release `vX.Y.Z` en GitHub con sus cuatro assets (consultando cada `PUBLISH_POLL_INTERVAL` s, como mucho `PUBLISH_TIMEOUT` s, 1800 por defecto; `GITHUB_TOKEN` es opcional, para el límite de peticiones; sin él se usa el token de un `gh` con sesión iniciada) y a que termine la ejecución de `release.yml` de ese commit, y se detiene antes si ha fallado;
3. exige que esa ejecución haya tenido éxito y verifica los assets con `bin/run-engine --verify-only`; cualquier fallo se detiene aquí con `main` intacto;
4. commitea en `bin/` los archivos que acaba de verificar, encima del commit de release (el commit del motor, que no cambia nada más);
5. solo entonces sube el commit del motor como `main` a Forgejo (un fast-forward), y el mirror lo lleva a GitHub.

Si se acaba el tiempo, se detiene antes del paso 3; ejecuta `mise run publish` otra vez para seguir esperando. Si la compilación falló, la etiqueta se queda: corrígelo y publica una versión nueva (una etiqueta publicada nunca se mueve).

El script no usa remotos de git. Lee `FORGEJO_URL` y `GITHUB_URL` del `.env` de la raíz del repositorio (ignorado por git). Un valor que termina en `.git` es la URL completa del repositorio; si no, es la cuenta y se le añade el nombre de la carpeta:

```sh
FORGEJO_URL=ssh://git@git.vk-studios.net:2222/vk3r          # + battle-station-plugin.git
GITHUB_URL=git@github.com:vk2r/battle-station.git
```

Para comprobar una Release a mano:

```sh
sha256sum -c SHA256SUMS
for f in engine liball_smi_amd.so; do
  cosign verify-blob-attestation --bundle provenance.sigstore.json --type slsaprovenance1 \
    --certificate-identity https://github.com/vk2r/battle-station/.github/workflows/release.yml@refs/tags/vX.Y.Z \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com "$f"
done
```
