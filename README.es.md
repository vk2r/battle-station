![BattleStation — monitor de hardware para la barra de Omarchy, con soporte para LLM locales](preview.png)
[English](README.md) | Español

**Mira tu GPU, CPU y RAM de un vistazo, directamente en la barra de Omarchy, y lo que tu LLM local les está haciendo.**

BattleStation es un pequeño widget para la barra de Omarchy que monitoriza tu hardware. Si ejecutas modelos locales con **Llama.cpp**, **Ollama**, **LM Studio** o **vLLM**, también muestra cuánta memoria de GPU ocupan y cuánto se ha llenado su contexto.

- **Hardware en vivo:** GPU, CPU y RAM en la barra, con la temperatura y el consumo de la GPU en el panel.
- **LLM locales:** los runtimes encontrados en tu equipo, su VRAM, contexto y salida, y **Desacoplar** para liberar la GPU.
- **Widget flotante:** saca el panel fuera de la barra y mantenlo en pantalla mientras trabajas.
- **BatteryProxy:** arranca un runtime cuando se le pide algo a un modelo y lo detiene cuando está inactivo, para que la GPU pueda dormir.
- **Multilingüe:** 8 idiomas.

## Instalación

Requiere Omarchy Quattro en x86_64. No hay que compilar nada: en la primera ejecución el plugin descarga el motor precompilado de su versión desde la GitHub Release y lo verifica.

```sh
omarchy plugin add https://github.com/vk2r/battle-station.git --enable
omarchy plugin enable io.github.vk2r.battle-station
```

### Requisitos

- **Omarchy Quattro** con su Quickshell compatible con plugins, en **x86_64**.
- **Un driver de GPU para tu tarjeta:**
  - **NVIDIA:** el driver propietario, que proporciona `libnvidia-ml.so`.
  - **AMD:** `libdrm`, que forma parte de una instalación estándar de Omarchy.
  - **Intel (Arc / Iris Xe):** el driver de kernel `i915` o `xe`.

  Sin una GPU compatible, la información de CPU, RAM y runtimes sigue funcionando.

- **`cosign`**, para comprobar que el motor descargado se compiló a partir de este código fuente (`sudo pacman -S cosign`), y **`curl`** para descargarlo.
- **`btop`**, para el botón **Traza** y el clic derecho.
- **`curl`, `jq` y systemd** (sesión de usuario), usados por **Desacoplar**. Normalmente ya están presentes en Omarchy.
- **Opcional, solo si los usas:**
  - Un runtime de LLM local: **Llama.cpp**, **Ollama**, **LM Studio** o **vLLM**. La sección de runtimes muestra solo los encontrados en tu equipo.
  - **`llama-fit-params`**, incluido con Llama.cpp junto a `llama-server`, para estimar la memoria de contexto de un modelo de Llama.cpp.
  - **El comando `lms` de LM Studio**, para que **Desacoplar** pueda descargar los modelos de LM Studio.

## Cómo funciona por dentro

```
/proc · GPU (all-smi) · APIs locales de los runtimes ──► motor (Rust) ──► EngineHub.qml ──► widget de barra + panel
                                                        una instantánea JSON cada 2 s
```

- **Un pequeño motor hace la lectura.** `bin/engine` (Rust, código fuente en `app/`) se ejecuta mientras el widget está cargado e imprime una instantánea JSON cada dos segundos. Usa menos del 1 % de un núcleo de CPU y unos 30 MiB de RAM.
- **Un motor, muchas vistas.** `EngineHub.qml` ejecuta un único proceso del motor y comparte sus instantáneas con todos los widgets de barra y con el panel. Esto importa con varios monitores, donde Omarchy crea una barra por pantalla: todas leen el mismo motor en lugar de arrancar cada una el suyo.
- **El hardware se lee del sistema.** CPU y RAM se leen de `/proc`. La memoria, carga, temperatura y consumo de la GPU vienen de [all-smi](https://github.com/lablup/all-smi), que también indica la marca de la tarjeta.
- **A los runtimes solo se les pregunta cuando ya están en marcha.** El motor consulta sus endpoints de estado locales en `127.0.0.1` (Llama.cpp 8080, Ollama 11434, LM Studio 1234, vLLM 8000) y los distingue por su unidad de systemd y la ruta de su ejecutable. No envía nada por la red, y nunca arranca, detiene ni reconfigura un runtime salvo que actives [BatteryProxy](#batteryproxy).
- **La memoria de GPU por runtime** se toma de la memoria por proceso de la GPU, así la barra puede mostrar cuánta VRAM ocupan los modelos, separada del resto de aplicaciones.
- **La interfaz solo dibuja.** El widget de barra y el panel son QML; muestran lo que diga la última instantánea. Lo único que cambia un runtime es **Desacoplar** y BatteryProxy, ambos por decisión tuya.

GitHub Actions compila el motor para cada versión y le añade una atestación de procedencia de compilación; el plugin solo lo ejecuta tras verificarlo. Hay más detalles, incluido cómo compilar el motor tú mismo, en [DEVELOPMENT.es.md](DEVELOPMENT.es.md).

## Uso

El widget vive en la barra y abre un panel con un clic. Su aspecto cambia según encuentre o no un runtime de LLM local en tu equipo:

<table>
  <tr>
    <th align="center">Con runtimes</th>
    <th align="center">Sin runtimes</th>
  </tr>
  <tr>
    <td align="center" valign="top"><img src="assets/preview/bar-with-runtimes.png" alt="Bar with a model loaded"></td>
    <td align="center" valign="top"><img src="assets/preview/bar-without-runtimes.png" alt="Bar with no model loaded"></td>
  </tr>
  <tr>
    <td align="center" valign="top"><img src="screenshots/with-runtimes.png" alt="Panel con un runtime"></td>
    <td align="center" valign="top"><img src="screenshots/without-runtimes.png" alt="Panel sin runtimes"></td>
  </tr>
</table>

- **Clic izquierdo** abre el panel.
- **Clic derecho** abre btop.

Al abrir el panel, sus anillos se llenan desde cero hasta sus valores actuales.

### La barra

Tres medidores de nivel muestran **CPU**, **RAM** y **carga de la GPU**. Un anillo aparece solo mientras hay un modelo cargado y muestra la memoria de GPU que ocupan los modelos. Los medidores laten mientras la GPU está generando.

Pasa el ratón por encima del widget para ver las cifras detrás de los medidores:

![Tooltip de la barra](screenshots/tooltip.png)

El tooltip también muestra la velocidad de generación del modelo cargado (tokens por segundo, en vivo y media) en Llama.cpp con `--metrics`, y en vLLM.

### Color de la GPU

La marca de tu GPU se detecta automáticamente y el plugin se colorea a juego: el medidor de **carga de la GPU**, en la barra y en el panel, es verde para NVIDIA, rojo para AMD y azul para Intel. Con otra tarjeta mantiene el color por defecto.

### El panel

- **Memoria de GPU** como anillo, dividida en _Modelos_, _Aplicaciones_ y _Libre_.
- Anillos de **Carga**, **CPU** y **RAM**, con temperatura y consumo para la GPU.
- **Runtimes** (sección _Motores_): Llama.cpp, Ollama, LM Studio y vLLM, solo los encontrados en tu equipo. Uno en marcha obtiene su propia tarjeta con su estado, modelo, llenado de contexto y salida, VRAM, CPU y RAM. Sin ningún runtime instalado, la sección se oculta.
- **Las barras de contexto y salida** pasan a verde, amarillo, naranja y rojo a medida que se llenan (50 %, 75 % y 90 %).
- **Desacoplar** libera la memoria de GPU descargando todos los modelos cargados. Ollama, LM Studio y el router de Llama.cpp siguen en marcha y vuelven a cargar un modelo en la siguiente petición. Un `llama-server` sin router, o vLLM, no pueden descargar un modelo, así que en su lugar se detiene su servicio de usuario de systemd.
- **Traza** abre btop.

El plugin solo lee información. Nunca arranca, detiene ni cambia un runtime salvo que pulses **Desacoplar** o actives BatteryProxy.

### Widget flotante

La chincheta (📌) arriba a la derecha del panel lo saca como una tarjeta flotante que se queda en pantalla por encima de tus ventanas, para que puedas vigilar la GPU mientras un modelo trabaja. Arrástrala por su cabecera y cambia su tamaño desde la esquina; su tamaño, posición y pantalla se recuerdan. Pulsa de nuevo la chincheta para acoplarla otra vez a la barra.

### Ajustes

![Ajustes](screenshots/settings.png)

Ábrelos con el engranaje (⚙) arriba a la derecha del panel; **← Atrás**, Retroceso o Esc los cierran.

- **Idioma:** inglés, alemán, francés, español, italiano, portugués, neerlandés o polaco. Por defecto sigue la distribución de tu teclado y, si no, la configuración regional del sistema.
- **GPU:** la tarjeta a seguir, si tienes más de una. Por defecto, la que tiene más memoria.
- **Items:** elige qué medidores muestra la barra: CPU, RAM, Carga y Modelos.
- **BatteryProxy:** lo activa o desactiva. **Configuración** abre los ajustes de tus runtimes (ver más abajo).

## BatteryProxy

En un portátil con GPU dedicada, simplemente preguntar a un runtime por su estado cada dos segundos mantiene despierta la GPU dedicada y agota la batería. BatteryProxy coloca un pequeño proxy delante de cada runtime para que la GPU solo se despierte cuando de verdad se usa un modelo.

![Runtime preparado detrás de BatteryProxy](screenshots/batteryproxy-ready.png)

**Cómo funciona:**

- **Un puerto por runtime.** BatteryProxy escucha en `127.0.0.1` en su propio puerto, delante del puerto oficial del runtime. Apunta tus aplicaciones al puerto de BatteryProxy (puedes modificar los puertos):

  | Runtime   | BatteryProxy | Runtime (puerto oficial) |
  | --------- | ------------ | ------------------------ |
  | Llama.cpp | `9080`       | `8080`                   |
  | Ollama    | `9434`       | `11434`                  |
  | LM Studio | `9234`       | `1234`                   |
  | vLLM      | `9000`       | `8000`                   |

- **Las llamadas a modelos despiertan el runtime.** Una petición que necesita un modelo (chat, completions, embeddings, rerank, TTS... la lista depende del runtime) arranca el runtime si está parado, espera a que responda a su comprobación de salud y luego reenvía la petición intacta, streaming incluido (SSE, chunked y WebSockets). Las peticiones desconocidas también lo despiertan, así nunca se pierde nada nuevo.
- **La monitorización nunca lo despierta.** Las peticiones de estado (`/health`, `/models`, `/metrics`, `/slots`, `/api/ps`, ...) se reenvían mientras el runtime está en marcha y las responde BatteryProxy mientras está parado, con una respuesta vacía o la última respuesta que recuerda. El widget también lee los runtimes a través de estos puertos, así que mirar la barra no despierta la GPU.
- **Los runtimes inactivos vuelven a dormir.** Tras 90 s sin llamadas a modelos (las peticiones aún en curso cuentan como uso), el runtime se detiene o se descargan sus modelos: Llama.cpp y vLLM se detienen, LM Studio descarga los modelos y detiene su servidor y su daemon, y Ollama mantiene su servicio pero descarga los modelos.
- **Tus propios servicios.** Si un servicio de tu usuario ya mantiene en marcha un runtime (por ejemplo un `llama-router.service` que arranca Llama.cpp al iniciar sesión), BatteryProxy lo toma a su cargo al arrancar: recuerda si el servicio estaba habilitado y en marcha, lo deshabilita y lo detiene. A partir de ahí arranca ese servicio con la primera llamada a un modelo y lo detiene tras 90 s sin uso, para que el runtime duerma de verdad (Llama.cpp no muestra RAM). Desactivar BatteryProxy en Ajustes deja cada servicio como estaba: habilitado de nuevo si lo estaba, arrancado si estaba en marcha. Nunca toca servicios del sistema (como el de Ollama, instalado por su instalador oficial): eso requeriría root, así que Ollama sigue en marcha y solo se descargan sus modelos. Esto solo funciona con los puertos de BatteryProxy: cualquier cosa que siga hablando con el puerto oficial del runtime (Llama.cpp 8080) falla mientras su servicio duerme, así que apunta tus aplicaciones al puerto de BatteryProxy. El registro de lo que ha tomado está en `~/.local/state/battlestation/units.json`; si BatteryProxy se detiene o la barra se reinicia, el siguiente BatteryProxy continúa desde ahí, y `engine restore` (en el `bin/` del plugin) devuelve los servicios a mano.
- **Cómo se arranca cada runtime:** en los demás casos, Llama.cpp y vLLM se ejecutan como hijos de BatteryProxy (y se detienen con él), y LM Studio mediante `lms daemon up` y `lms server start`. Ollama se deja en marcha como su propio servicio y solo se cargan y descargan sus modelos. BatteryProxy añade al comando solo lo que necesita: el puerto oficial y, para Llama.cpp, `--metrics --slots` para que el panel pueda mostrar contexto y salida.
- **La lista de runtimes se recuerda.** Con BatteryProxy activado, y siempre en portátiles híbridos, el motor comprueba una vez qué runtimes están instalados y guarda el resultado en `~/.local/state/battlestation/engines.json`; no vuelve a escanear hasta que pulses **Actualizar** en el panel, porque escanear puede despertar la GPU dedicada.
- **En el panel**, un runtime en espera detrás de BatteryProxy muestra **⚡ Preparado**; su tooltip indica en qué puerto escucha BatteryProxy.
- BatteryProxy se ejecuta aparte del motor del widget, así que reiniciar la barra no detiene tus runtimes. Desactivarlo en Ajustes lo detiene.

**Configuración.** Cada runtime tiene un archivo TOML preconfigurado en el plugin (`app/runtimes/`): puertos, el comando que lo arranca, qué peticiones lo despiertan, el tiempo de inactividad y qué hacer cuando está inactivo. **Configuración** en Ajustes los copia a `~/.config/battlestation/runtimes/` y abre esa carpeta. Tu archivo se superpone al del plugin clave por clave, así que puedes dejar en él solo lo que cambies (por ejemplo `[idle] after = "5m"`, o la ruta absoluta de `llama-server`) y seguir recibiendo las actualizaciones del plugin para el resto. vLLM lee sus ajustes de `vllm serve` de `~/vllm/config.yaml`.

## Actualizar o eliminar

```sh
omarchy plugin add https://github.com/vk2r/battle-station.git --enable
```

```sh
omarchy plugin disable io.github.vk2r.battle-station
omarchy plugin remove io.github.vk2r.battle-station
```

Desactiva BatteryProxy en Ajustes **antes** de deshabilitar o eliminar el plugin: así se devuelve cualquier servicio tuyo que hubiera tomado (ver [Tus propios servicios](#batteryproxy)). Si eliminaste el plugin con BatteryProxy activado, el servicio queda deshabilitado; lee su nombre en `~/.local/state/battlestation/units.json` y ejecuta `systemctl --user enable --now <nombre>` (por ejemplo `llama-router.service`).

El plugin no crea servicios. Fuera de su propia carpeta solo escribe sus ajustes en `~/.config/omarchy/shell.json` y, si usaste BatteryProxy, `~/.local/state/battlestation/` y `~/.config/battlestation/` (esta última solo si pulsaste **Configuración**); elimina esas dos carpetas para limpiarlo todo.

## Agradecimientos

Gracias a [LLM Monitor](https://github.com/uBruckhaus/omarchy-llm-usage) por la estructura del proyecto y algunos de los componentes sobre los que se construye BattleStation.

## Licencia

[MIT](LICENSE). El motor incluido contiene [all-smi](https://github.com/lablup/all-smi) bajo la [Licencia Apache 2.0](licenses/all-smi-Apache-2.0.txt); consulta [`licenses/THIRD-PARTY.txt`](licenses/THIRD-PARTY.txt) para el resto.
