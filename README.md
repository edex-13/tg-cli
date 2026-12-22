# tg · TechGrow CLI

Servicios, memoria JVM y Git para varios repositorios desde una terminal.

| Necesidad | Comando |
| --- | --- |
| Abrir el menú | `tg` |
| Ver ramas y cambios | `tg status` / `tg st` |
| Levantar y administrar servicios | `tg up` / `tg u` |
| Ejecutar Git en varios repos | `tg git` / `tg g` |
| Traer dev a la rama actual | `tg sync` / `tg sy` |
| Verificar y abrir merge request | `tg pr` / `tg mr` |
| Crear o cerrar un feature | `tg flow` |
| Ir a la raíz del backend | `tg b` / `tg back` |
| Ver y cambiar el proyecto activo | `tg project` / `tg project use <proyecto>` |
| Configurar rutas y preferencias | `tg config` |

El menú permite buscar escribiendo y conserva el cursor al volver de una acción. Git y flow explican cada operación. Esc cancela y vuelve al inicio; los errores se muestran sin cerrar el menú. `tg <comando> --help` incluye ejemplos. Las consultas de repos, configuración, sync, PR y compilación del BOM muestran actividad y tiempo transcurrido; al redirigir la salida no se imprime la animación.

## Instalar y actualizar

Requiere Rust y Git. Los servicios necesitan sus herramientas habituales: JDK/Maven o Node/npm.

```powershell
cargo install --path . --force
tg config
```

`tg config` abre el menú de configuración. También puedes entrar directamente con `tg config repos`, `tg config git`, `tg config tenant`, `tg config memoria`, `tg config frontend`, `tg config tareas` o `tg config proyecto`. La última opción genera `tg.toml` a partir de los servicios del directorio del proyecto.

Para cambiar la carpeta de la terminal con `tg b`, activa la integración de PowerShell:

```powershell
tg shell-init | Out-String | Invoke-Expression
tg b
```

Añade la primera línea a `$PROFILE` para cargarla al abrir la terminal. `tg b --print` devuelve la ruta del backend.

La configuración global se guarda en `%APPDATA%\tg\config.toml` en Windows. Un `tg.toml` del proyecto define servicios, comandos, puertos, repositorios y configuración de Git.

`tg project use` guarda el proyecto activo para las siguientes terminales. `tg up`, Git, `tg b` y `tg config tenant` usan ese proyecto. `--project` cambia el proyecto para un solo comando.

```powershell
tg project
tg project use gastro
tg up --core
tg project use empresas
tg config tenant
tg up --core
tg --project gastro status
```

Para agregar un proyecto, usa `tg project init C:\proyectos\nuevo` si todavía necesita `tg.toml` y luego `tg project use C:\proyectos\nuevo --as nuevo`. Si dos proyectos comparten puertos, detén el primero antes de iniciar el segundo.

## Selección de repositorios

Los comandos comparten estas opciones, que son mutuamente excluyentes:

```powershell
tg git --all status
tg git --repos auth,pos status
tg git --last status
```

Sin opciones, Git/sync usan el repositorio del directorio actual cuando está registrado; fuera de él preguntan el alcance. `tg pr` ofrece las features registradas y permite elegir repos directamente. Sin features conserva el comportamiento por directorio. `tg status` muestra todos por defecto.

El selector muestra **RAMA | REPOSITORIO | CAMBIOS | URL**. Agrupa por rama, deja dev/main al final y permite buscar por rama, nombre o URL completos. Los valores largos se ajustan al ancho disponible.

- Amarillo: `● cambios`.
- Verde: `✓ limpio`.
- Rojo: conflictos o error de inspección.

Espacio marca, → marca todos los resultados del filtro, ← los desmarca y Enter confirma. La selección anterior se recuerda. Los símbolos y textos siguen funcionando con `NO_COLOR`.

## Git y flujo de trabajo

Las opciones de tg van antes de la operación; el resto se envía a Git:

```powershell
tg git --repos auth,pos add --all
tg git --repos auth,pos commit -m "Corrige validación"
tg git --all fetch
tg git --all stash list
tg sync --repos auth,pos
tg sync --from dev --rebase
tg pr --all --check
tg pr --title "Corrige validación" --draft
tg flow init-feature --name nueva-pantalla --all
tg flow finish --all
```

Git admite status, add, commit, pull, fetch, push, stash, checkout, switch, branch, log, diff y merge. Un fallo en algún repositorio produce un código de salida de error. Los commits usan la identidad, hooks y firma configurados en cada repositorio.

`sync` guarda temporalmente los cambios locales, integra la rama indicada y trata de restaurarlos. Los conflictos se reportan con instrucciones para resolverlos. `pr` verifica la integración antes de publicar y usa las push options de GitLab.

## Seguimiento de features

```powershell
tg flow init-feature --name checkout --repos pos,bff
tg flow add --feature checkout --repos auth
tg flow status --feature checkout
tg pr --feature checkout --check
tg pr --feature checkout
```

Al iniciar una feature, tg guarda su rama, la rama base y el commit inicial de cada repo incorporado. El registro vive en `%APPDATA%\tg\features.json`, separado por las raíces del proyecto, y se conserva entre terminales.

Al consultar o publicar, vuelve a revisar Git en todos los repos configurados y en los vinculados previamente:

- Los repos elegidos al inicio que no tienen trabajo se omiten del PR automáticamente.
- Un repo añadido después fuera del CLI se detecta si tiene la misma rama local de la feature.
- Se detectan commits y cambios pendientes, incluidos archivos nuevos sin trackear. Los archivos ignorados por Git no cuentan.
- Los cambios revertidos sin diferencia final y las ramas ya integradas en la base dejan de contar como trabajo pendiente.
- `tg flow add` crea o selecciona la rama de la feature para incorporar nuevos repos. Si estás en la rama base, puede conservar los cambios locales que Git permita trasladar.

Los cambios en otra rama se muestran aparte: para asociarlos usa `tg flow add`. Los cambios pendientes de otra feature deben guardarse antes de cambiar de rama. No se hacen commits automáticamente.

Con `tg pr`, elige la feature por nombre. También puedes usar `tg flow finish --feature checkout`. Los repos con trabajo en esa feature se verifican contra su rama base; `--target` permite elegir otro destino. Si un repo usado está en otra rama y está limpio, tg cambia a la rama de la feature. Si tiene trabajo pendiente en otra rama, lo indica antes de cambiar cualquier repo.

`--feature` es excluyente con `--all`, `--repos` y `--last`. Esas opciones siguen disponibles para publicar repos directamente. `--dry-run` muestra el plan sin crear ramas ni modificar el registro de features.

## Servicios

El fondo es negro en menús, panel, tareas y memoria. La selección usa texto cian, negrita, cursor y subrayado; los servicios marcados se distinguen en verde y el panel con foco tiene borde cian. Los repos conservan sus indicadores de cambios en amarillo, limpios en verde y conflictos en rojo. Flechas navegan, escribir filtra y Esc vuelve. Las confirmaciones aceptan `s`/`sí` y `n`/`no`; Enter respeta el valor indicado.

Las listas se ajustan a la altura disponible, la navegación mantiene visible el elemento seleccionado y la ayuda del panel admite flechas y PageUp/PageDown. Los comandos de la barra inferior se muestran completos por grupos al navegar con Tab y las flechas.

```powershell
tg up                       # elegir servicios
tg up --core                # obligatorios
tg up --all                 # todos
tg up --build               # compilar todo desde cero, sin arrancar
tg up --build --only pos,front # limitar la compilación limpia
tg up --last                # repetir selección
tg up --with pos,facturacion # obligatorios más los indicados
tg up --only pos            # exactamente los indicados
tg up pos                   # un servicio en primer plano
tg up tenant                # recrea la base, corre tenant y carga el seed
tg up tenant --migrate-only # migraciones
tg up bom                   # instalar BOM
tg up --skip-build          # omitir BOM
tg up --no-kill              # conservar procesos que ocupan puertos
tg --dry-run up pos --clean  # revisar el plan sin arrancar ni borrar
```

Las formas de seleccionar servicios son mutuamente excluyentes. El arranque respeta el orden del proyecto y sus comprobaciones de disponibilidad. La simulación también funciona con un servicio individual y con `--clean`.

### Comprobar una compilación desde cero

`tg up --build` (también `--build-only`) compila todos los servicios registrados. En el stack predeterminado incluye tenant; con `tg.toml` respeta los servicios declarados. Admite las mismas selecciones (`pos`, `--only`, `--core`, `--with`, `--last`, `--all`) y `tg up bom --build` para el BOM solamente.

- Java: reconstruye e instala primero el BOM y sus módulos, luego los servicios, con `mvn clean install -T 1C -U`. Desactiva la [caché de compilación de Maven](https://maven.apache.org/extensions/maven-build-cache-extension/usage.html#disable-cache). Compila también los tests, pero no los ejecuta.
- Frontend: limpia `dist`, `storybook-static`, `node_modules/.cache` y la [caché de Angular](https://angular.dev/cli/cache/clean), respetando su ruta configurada. Ejecuta `npm run build`, conservando el builder TG y la configuración de entrega del proyecto. Para Storybook compila primero la librería y después `npm run build-storybook`; vuelve a limpiar la caché Angular entre ambos.
- Conserva las dependencias descargadas en `.m2` y `node_modules`; no reinstala paquetes. La limpieza afecta a artefactos y cachés de compilación. Los scripts `build` del proyecto deben ser tareas finitas de compilación.
- No arranca servicios, libera puertos ni ejecuta tenant o cambios en bases. Rechaza `--tenant` y `--skip-build`. Se detiene con error ante el primer fallo; `--clean` y `--force-bom-clean` son redundantes en este modo.
- `tg up --build --dry-run` muestra los comandos y la limpieza sin ejecutar cambios ni guardar una selección nueva.

### Compilación de desarrollo

- Los servicios Java arrancan con `spring-boot:run -Dmaven.test.skip=true`: Maven compila el código principal y procesa recursos, pero omite compilar los tests ([propiedad oficial de Maven](https://maven.apache.org/plugins/maven-compiler-plugin/testCompile-mojo.html#skip)). Para ejecutar pruebas usa la tarea `tests` o `mvn test`. Los comandos personalizados de `tg.toml` conservan sus propios argumentos.
- El BOM se verifica e instala con Maven antes de arrancar servicios Java, incluso con `tg up pos`. La terminal y el panel usan el mismo reactor paralelo (`-T 1C`) y respetan el wrapper del proyecto. Una selección exclusivamente frontend omite este paso.
- Después del BOM y del tenant opcional, Angular y Storybook comienzan a compilar mientras arranca config. Cuando config responde, auth y los demás servicios Java arrancan juntos, sin esperar a que auth esté listo. Solo config actúa como requisito previo en el stack predeterminado. Los comandos personalizados y las dependencias explícitas (`gate`) de `tg.toml` conservan su orden. Si una dependencia falla, los siguientes servicios se bloquean con una explicación en sus logs.
- Los chequeos de salud consultan hasta ocho servicios a la vez. Una dependencia espera solo su propio chequeo; basta recibir el estado HTTP, sin esperar el cuerpo ni el cierre de la conexión.
- Se eliminó la comprobación que saltaba el BOM por la fecha del JAR más reciente: podía ocultar cambios de otro módulo, recursos o instalaciones faltantes en `.m2`. No hay una caché propia de compilados: Maven evalúa su ciclo incremental en cada ejecución. No se fuerza modo offline ni se desactiva su comprobación de dependencias.
- `--skip-build` es una omisión explícita del BOM y puede reutilizar librerías antiguas. `--force-bom-clean` reconstruye el BOM desde cero; `--clean` elimina los `target` antes del arranque.

Medición de referencia en copias aisladas de `svc-pos`, ambas sin `target`: la fase de preparación `test-compile` pasó de **40,7 s a 26,4 s** al omitir 135 fuentes de tests, manteniendo la compilación principal. Es una medición de compilación, no del arranque completo ni de una ejecución incremental sin cambios.

La prueba `cargo test measure_startup_overlap -- --ignored --nocapture` levanta procesos HTTP locales aislados y comprueba que auth y pos esperan a config, pos empieza antes de que auth esté listo y el front comienza desde el principio. Compara ese orden con el anterior, que esperaba a auth y arrancaba el front al final. Mide el planificador con demoras controladas, no la compilación real de Angular o Java.

El build del frontend en el panel usa desarrollo. En el frontend Gastro, `front_build = "npm run build:dev"` y `npm run watch` invocan directamente el target Angular `build-app:development`, sin ejecutar la validación TG. TypeScript, los templates y la recarga de cambios siguen activos. Para una entrega, `npm run build` conserva el builder con validación TG y la configuración de producción. El valor genérico para otros proyectos es `ng build --configuration development`; `front_build` permite elegir su comando. Los ejecutables locales de `node_modules/.bin` tienen prioridad sobre los globales.

### Recrear la base del tenant

```powershell
tg config tenant
tg up tenant
tg up tenant --no-seed --yes
tg up tenant --seed --yes
tg up tenant --backup "C:\datos\tenant.tar"
tg up tenant --backup-url "https://ejemplo.com/tenant.tar" --backup-container mi-postgres
tg --dry-run up tenant --seed
tg up --core --tenant
```

`tg up tenant` pregunta si quieres cargar el backup y confirma el reemplazo de la base. Recrea la base, ejecuta el microservicio Java de tenant y carga el `.tar` cuando lo eliges. `--yes` confirma el reemplazo, y `--seed` elige importar en automatización. `--no-seed` deja el esquema y los datos creados por el microservicio. `--migrate-only` ejecuta el microservicio sobre la base existente.

En Empresas, `tg up tenant` ejecuta primero `servicio-tenant` sobre la base maestra configurada. `tg up tenant --master-only` aplica solo esa fase y prepara el registro de tenants y los clientes OAuth.

Para ejecutar Java desde la máquina local, PostgreSQL debe tener su puerto publicado en Docker. La conexión de `tg config tenant` debe poder crear y eliminar bases. Si falla la migración o la carga, el CLI devuelve el nombre original a la base anterior. Cuando termina bien, activa la nueva y elimina la anterior.

`--backup` admite archivos PostgreSQL de confianza en formato `.tar` (`pg_dump --format=tar`). Restaura los datos de todas las tablas y secuencias del backup sobre el esquema migrado. Flyway conserva el historial generado en la base nueva. El backup debe corresponder al esquema del proyecto. `--backup-url` descarga el archivo y guarda `tenant-seed.tar` en la carpeta interna del proyecto, cuya ruta aparece en la salida.

`tg config tenant` guarda por proyecto el contenedor Docker, la base destino, el usuario, el puerto interno, la autenticación y la ruta opcional del `.tar` (`seed_file`). La base maestra es opcional y sirve para consultar el rol del tenant. La contraseña se escribe de forma oculta. Pulsa Enter para conservar el valor mostrado.

`--backup` y `--backup-url` eligen el origen para una ejecución. `--seed` usa el archivo configurado o la última descarga del proyecto. Gastro conserva los valores de la configuración anterior mientras configuras su perfil.

`--backup-container` y `--backup-database` cambian el destino para esa ejecución.

`--dry-run` muestra el plan sin descargar el archivo ni conectarse a PostgreSQL. Con una selección de servicios, la carga se ejecuta antes del arranque y lo detiene si falla.

En el panel:

| Tecla | Acción |
| --- | --- |
| ↑ / ↓ | Elegir servicio o desplazar logs según el foco |
| Enter / Tab | Enfocar el visor |
| Espacio | Marcar servicios para acciones en lote |
| a / r / s | Arrancar / reiniciar / detener |
| b / B | Compilar servicio / reinstalar BOM y reiniciar |
| t / T | Tareas del proyecto / migraciones |
| m | Editar memoria JVM |
| : | Escribir comandos de tg con autocompletado |
| / / f | Filtrar logs / seguir su final |
| o / e | Abrir URL / carpeta |
| ? | Ayuda contextual |
| q | Salir con confirmación |

## Memoria de los microservicios

Cada servicio Maven toma su memoria de `[heap.<alias>]`; los demás usan `[heap.default]`. Ejemplo en `config.toml`:

```toml
[heap.default]
max_mb = 512
min_mb = 256

[heap.pos]
max_mb = 768
min_mb = 128
```

`tg up --max-heap 1024` cambia solo Xmx durante ese arranque y conserva el Xms propio de cada servicio. `--min-heap` funciona igual. Se rechazan valores cero y combinaciones con Xms mayor que Xmx.

Pulsa **m** en el panel:

- El primer número escrito reemplaza el valor seleccionado; Tab cambia de campo.
- **Enter** guarda para el próximo arranque. El proceso actual conserva su límite y muestra el cambio pendiente.
- **Ctrl+R** guarda y reinicia únicamente ese servicio si está activo; si está detenido, queda listo para su próximo arranque.
- Cambiar de servicio requiere guardar las ediciones pendientes; Esc las descarta.

Los límites se pasan a las JVM hijas mediante `_JAVA_OPTIONS`, con alcance exclusivo al proceso lanzado. Esto evita que un valor fijo en el POM o en el entorno anule el heap elegido, y conserva las demás opciones JVM. Esta prioridad corresponde a HotSpot (OpenJDK/Oracle): [orden de lectura de opciones en OpenJDK](https://github.com/openjdk/jdk/blob/jdk-25%2B36/src/hotspot/share/runtime/arguments.cpp#L3365).

Xmx limita el heap, no toda la RAM del proceso; Maven y la aplicación también son procesos distintos. El panel muestra los límites usados al arrancar, separados de los valores pendientes. Los servicios Node no reciben límites JVM de tg.

Los archivos de entorno de los servicios se leen al arrancar; el CLI no los reconfigura ni los reescribe.

## Verificación

```powershell
cargo test --offline
cargo build --offline --release
powershell -NoProfile -File scripts/test-shell-integration.ps1
powershell -NoProfile -File scripts/test-jvm-memory.ps1
powershell -NoProfile -File scripts/test-up-build.ps1 -BinaryPath target/release/tg.exe
cargo test --offline modules::database::tests::docker_reset_and_editable_sql_work_in_an_isolated_container -- --ignored --nocapture
```

La prueba de memoria utiliza un proyecto temporal y el plugin Spring Boot 4.0.2 disponible en Maven local. Mide Xmx/Xms en la JVM hija con un POM y un entorno deliberadamente contradictorios, prueba dos tamaños y comprueba que la simulación no arranque ni borre archivos. No levanta los microservicios del usuario.

La prueba de compilación utiliza un BOM y un servicio Java temporales, con plugins disponibles en Maven local. Comprueba cambios de código y recursos compartidos, reposición de artefactos faltantes en `.m2`, omisión de tests y cancelación del arranque si falla el BOM. Su namespace Maven es único y se elimina al terminar.

La prueba de PostgreSQL crea su propio contenedor `postgres:18` sin puertos publicados ni datos del usuario, verifica borrado/recreación y carga SQL, y elimina únicamente ese contenedor al terminar.
