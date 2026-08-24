# tg — TechGrow Developer CLI

CLI multi-repositorio para el equipo de TechGrow. Un feature vive repartido en varios repos con su propio git; `tg` lo trata como **una sola unidad de trabajo**: lo arranca, lo mantiene sincronizado con `dev`, lo pausa a medias y lo publica en GitLab en todos los repos a la vez.

| Necesidad                                        | Comando                        |
| ------------------------------------------------ | ------------------------------ |
| ¿cómo está todo?                                 | `tg status`                    |
| traer `dev` a mi rama (`git pull origin dev`)     | `tg sync`                      |
| verificar conflictos y abrir las merge requests   | `tg pr`                        |
| dejar un feature a medias y cambiar de tarea      | `tg park`                      |
| retomarlo tal como lo dejé                        | `tg resume`                    |
| cualquier comando de git sobre varios repos       | `tg git <op>`                  |
| levantar el stack y gobernarlo (servicios + comandos CLI en una ventana) | `tg up`          |
| borrar los `target` de Maven                      | `tg clean`                     |

Incluye además automatización de flujo (`feature`, `hotfix`, `resolve-bug`) y gestor de archivos `.env`. Diseñado para convivir con microservicios Spring Boot y apps React / Next.js / Angular.

```
  ████████╗  ██████╗
  ╚══██╔══╝ ██╔════╝
     ██║    ██║  ███╗
     ██║    ██║   ██║
     ██║    ╚██████╔╝
     ╚═╝     ╚═════╝

  ¡Hola, <tu-nombre>!  TechGrow developer CLI
```

---

## 1. Requisitos

- **Rust toolchain** (`rustup` + `cargo`, edición 2021). Instalación: <https://rustup.rs>
- **Git** disponible en el `PATH` (el CLI invoca el binario `git` del sistema).

---

## 2. Compilación

### 2.1. Windows nativo (recomendado para uso diario)

Desde **PowerShell** o **cmd** en Windows, la forma más limpia es dejar que cargo lo instale:

```powershell
cargo install --path .
```

Compila en modo release y copia el binario a `%USERPROFILE%\.cargo\bin\tg.exe`, que **ya está en el `PATH`** si tienes Rust instalado — no hay que tocar variables de entorno. Para actualizarlo tras cambiar el código, el mismo comando con `--force`:

```powershell
cargo install --path . --force
```

Comprueba que quedó disponible desde cualquier carpeta:

```powershell
cd C:\
tg --version
tg status
```

Si prefieres el binario a mano: `cargo build --release` lo deja en `target\release\tg.exe`, y lo copias a cualquier carpeta que esté en tu `PATH`.

### 2.2. WSL (Linux dentro de Windows)

Si compilas/usas el CLI dentro de WSL (Ubuntu, Debian, etc.):

```bash
rustup default stable
cargo build --release
# binario en target/release/tg
sudo cp target/release/tg /usr/local/bin/tg
```

> **Importante:** WSL y Windows nativo son sistemas de archivos distintos. Si trabajas con repos clonados en Windows (ej. `C:\techgrow\back\svc-foo`) usa la versión nativa de Windows; si trabajas dentro del sistema de archivos de WSL (`/home/<tú>/techgrow/back/svc-foo`) usa la build de WSL. Mezclar ambos suele dar problemas de rendimiento y permisos.

### 2.3. Compilación cruzada desde WSL hacia Windows

Si prefieres compilar `tg.exe` desde WSL:

```bash
rustup target add x86_64-pc-windows-gnu
sudo apt install mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
# binario en target/x86_64-pc-windows-gnu/release/tg.exe
```

---

## 3. Primer arranque

Solo ejecuta:

```
tg
```

Si no existe configuración, se lanza un asistente que te preguntará:

1. **Tu nombre** (lo usará para saludarte cada vez que abras el CLI).
2. **Ruta raíz del backend** (default: `/techgrow/back/` en Linux/WSL, `C:\techgrow\back\` en Windows si corresponde).
3. **Ruta raíz del frontend** (default: `/techgrow/front/`).
4. **Rama dev por defecto** (default: `dev`).

A continuación detecta automáticamente los proyectos válidos según la convención de nombres:

| Prefijo  | Tipo     | Ubicación  |
| -------- | -------- | ---------- |
| `svc-*`  | backend  | back/      |
| `bom-*`  | backend  | back/      |
| `app-*`  | frontend | front/     |

Carpetas que no cumplan ninguno de esos prefijos se ignoran (las puedes registrar manualmente al final del asistente).

El asistente **imprime en pantalla todos los microservicios detectados, agrupados por prefijo**, para que verifiques que el CLI identificó todo correctamente antes de guardar. Si algo no aparece (o sobra), puedes elegir cuáles registrar con un menú multiselección.

---

## 4. Dónde se guarda la configuración

`tg` guarda su configuración en la ubicación estándar del sistema operativo:

| SO            | Ruta                                                             |
| ------------- | ---------------------------------------------------------------- |
| **Windows**   | `%APPDATA%\tg\config.toml` <br>(ej. `C:\Users\<tú>\AppData\Roaming\tg\config.toml`) |
| **WSL/Linux** | `$XDG_CONFIG_HOME/tg/config.toml` <br>(típicamente `~/.config/tg/config.toml`) |
| **macOS**     | `~/Library/Application Support/tg/config.toml`                   |

Es un archivo TOML editable a mano si en algún momento prefieres cambiarlo sin pasar por el asistente. Para reconfigurar desde el CLI:

```
tg config
```

Campos que solo se editan a mano (todos tienen default, no hace falta ponerlos):

| Campo                     | Default        | Para qué                                                        |
| ------------------------- | -------------- | --------------------------------------------------------------- |
| `dev_branch`              | `"dev"`        | rama base de `tg sync` y de `tg flow init-feature`               |
| `remote`                  | `"origin"`     | remoto usado por `sync`, `push` y las merge requests             |
| `mr_target`               | = `dev_branch` | rama destino de las MR, si es distinta de la rama de desarrollo  |
| `mr_remove_source_branch` | `true`         | pedir a GitLab que borre la rama al mergear                      |

> Si tu rama de desarrollo se llama `main` en vez de `dev`, basta con `dev_branch = "main"`: todos los comandos siguen ese valor. Los mensajes del CLI muestran siempre la rama real que va a usar.

---

## 5. Modos de ejecución

### Interactivo

```
tg
```

Menú corto con lo del día a día. Lo ocasional (`clean`, `parked`, `env`, `config`) vive detrás de `otros…`, para que la lista que lees en cada arranque no estorbe:

```
? ¿Qué hacemos?
> resume   retomar un trabajo pausado      ← solo aparece si hay algo pausado
  status   cómo está todo
  sync     traer dev a mi rama
  pr       verificar dev y abrir merge request
  park     pausar el trabajo actual
  up       centro de control: servicios + comandos CLI
  flow     nueva rama (feature / hotfix / resolve-bug)
  git      comando de git multi-repo
  otros…                                   ← clean · parked · env · config
  salir
```

`up` pregunta lo mínimo, con el caso habitual primero:

```
? ¿Qué levanto?
> obligatorios + elegir opcionales
  solo los obligatorios
  todos los servicios
  un solo servicio, en esta terminal…
```

Después de cada acción vuelves directo al menú — **no pregunta "¿algo más?"**. `Esc` (o `salir`) cierra.

### Te enseña el comando largo

Cuando algo se resolvió por menús, al final te muestra la forma headless equivalente. Así la segunda vez no pasas por el menú:

```
Resumen
───────
ℹ 4 actualizados · 0 con conflictos

  ≡ tg sync --repos svc-usuarios,svc-tenant,svc-pos,bom  ← sin menús la próxima vez
```

Solo aparece si de verdad hubo alguna pregunta: si ya escribiste los flags, no te repite lo que acabas de teclear.

### Escribir menos

| Completo   | Corto | Completo | Corto |
| ---------- | ----- | -------- | ----- |
| `tg status` | `tg st` | `tg park`   | `tg pk` |
| `tg sync`   | `tg sy` | `tg resume` | `tg re` |
| `tg pr`     | `tg mr` | `tg git`    | `tg g`  |
| `tg up`     | `tg u`  |             |         |

Combinado con `-l` (los repos del comando anterior), el ciclo típico queda en muy pocas pulsaciones:

```bash
tg sy -l      # traer dev a los mismos repos de antes
tg mr -l      # verificar y abrir las MRs de esos mismos
```

### Headless (con flags)

Todo lo que el modo interactivo hace, lo puedes ejecutar sin pasar por menús:

```
tg config
tg status
tg sync --all
tg pr --all
tg park --name login --note "falta el guard"
tg resume login
tg git --all pull
tg git --all stash pop
tg git --repos svc-auth,app-portal status
tg flow init-feature --name login --repos svc-auth,app-portal
tg flow init-hotfix --name auth-bug --base main --all
tg flow init-resolve-bug --name memory-leak --base release/v2 --all
tg env list --repo svc-auth
tg env switch --repo svc-auth --example .env.example.telepresence
```

Ayuda completa con `tg --help` y `tg <subcomando> --help`.

---

## 6. El ciclo de vida de un feature

Los cinco comandos que cubren el día a día, en orden de uso:

```
tg flow init-feature --name login --all     # 1. arrancar en todos los repos
tg sync --all                               # 2. traer dev mientras desarrollas
tg park                                     # 3. dejarlo a medias y cambiar de tarea
tg resume login                             # 4. retomarlo tal como lo dejaste
tg pr --all                                 # 5. verificar dev y abrir las MRs
```

### 6.1. Selección de repos: una regla para todos los comandos

Cada comando multi-repo resuelve **a qué repos aplicar** en este orden:

| Prioridad | Cómo                      | Ejemplo                       |
| --------- | ------------------------- | ----------------------------- |
| 1         | `--repos a,b`             | `tg sync --repos auth,portal` |
| 2         | `--all`                   | `tg sync --all`               |
| 3         | `--last` / `-l`           | `tg pr -l` (los del comando anterior) |
| 4         | **el repo donde estás**   | `cd svc-pos && tg git stash pop` |
| 5         | pregunta el alcance       | `tg sync` (fuera de un repo)  |

### Reutilizar la selección anterior

Un feature suele tocar los mismos 5 o 6 microservicios durante varios comandos seguidos. `tg` recuerda **la última selección** y te la ofrece de dos formas:

```bash
tg sync --repos usuarios,tenant,pos,bom     # 1. eliges una vez
# ...trabajas...
tg pr -l                                     # 2. los mismos, sin volver a elegir
```

Y en modo interactivo aparece **primero** en el menú, así que es una sola tecla:

```
? ¿De qué repos publicar la merge request?
> Los del último comando — 4 repos (svc-usuarios, svc-tenant, svc-pos, +1) · sync
  Todos (15 repos)
  Elegir algunos…
```

Si eliges *Elegir algunos…*, la lista de checkboxes **arranca con la selección anterior ya marcada**, así que "los mismos menos uno" es un espacio, no seis.

Detalles:

- Se guarda en `state.json` junto a `config.toml`.
- **No** se recuerda la inferencia por directorio: estar dentro de un repo no es una selección deliberada, y no debe pisar tu conjunto de trabajo.
- `tg status` sin flags tampoco la pisa (es un panorama, no una selección).
- Si no hay nada recordado, o los repos ya no están registrados, `--last` falla diciéndote qué usar en su lugar.

Aplica a `git`, `sync`, `pr` y `flow init-*`. Dos excepciones deliberadas:

- **`tg status`** — por defecto muestra **todos** los repos; es un panorama, no una operación.
- **`tg park`** — por defecto detecta **todos los repos con trabajo sin terminar**, porque un feature pausado abarca todos los repos que tocaste, no solo el que tienes abierto.

`--repos` acepta **nombres parciales**: `--repos auth` encuentra `svc-servidor-autenticacion`. Si el fragmento es ambiguo el CLI te lo dice en vez de adivinar:

```
✗ `svc` es ambiguo — coincide con: svc-auth, svc-pay
```

### En modo interactivo

Cuando no pasas flags, primero te pregunta el alcance, así que **"todos" es una sola tecla**:

```
? ¿A qué repos aplicar?
> Todos (15 repos)
  Elegir algunos…
```

Si eliges *Elegir algunos*, aparece la lista con checkboxes. Las teclas reales de esa lista son:

| Tecla              | Qué hace                                            |
| ------------------ | --------------------------------------------------- |
| `espacio`          | marca / desmarca el repo bajo el cursor              |
| `→`                | marca **todos** los visibles                         |
| `←`                | desmarca todos                                       |
| *escribir texto*   | filtra la lista                                      |
| `enter`            | confirma                                             |

> No hay tecla `a` para "todos" — es `→`. Combina bien con el filtro: escribe `svc-serv`, pulsa `→` y quedan marcados solo esos.

La lista se muestra completa (sin paginar a 7 elementos) para que no tengas que hacer scroll.

---

### 6.2. `tg status` — panorama de todos los repos

```
tg status                       # todos
tg status --repos auth,pos      # solo algunos
```

```
  REPO                RAMA                             SYNC  CAMBIOS          ESTADO
  svc-admin           feature/personalizacion_app      ↓2    limpio           atrasado
  svc-organizacion    feature/programacion_ajustes_v4  =     1 mod + 2 nuevo  en progreso
  svc-pos             fix/pos-validacion-request-dto   ↑1    limpio           ok
```

- **SYNC** — `↑n` commits tuyos sin subir, `↓n` commits del remoto sin traer, `=` al día, `sin upstream` = la rama nunca se ha subido.
- **CAMBIOS** — `n mod` archivos trackeados modificados, `n nuevo` archivos sin trackear.

Los 14 repos se inspeccionan **en paralelo** (~0.4 s en total), y debajo de la tabla el CLI resume qué acción toca.

---

### 6.3. `tg sync` — traer `dev` a tu rama actual

Atajo a `git pull origin dev` **estando en tu rama de feature**, con las protecciones que a mano se olvidan:

```
tg sync                  # el repo donde estás
tg sync --all            # los 14 de una vez
tg sync --from main      # otra rama origen
tg sync --rebase         # integrar con rebase en vez de merge
tg sync --no-stash       # no guardar cambios sin commitear (salta esos repos)
```

Por cada repo:

1. `git fetch origin dev`.
2. Si no hay nada nuevo, **no toca el árbol de trabajo** y reporta `ya al día`.
3. Si tienes cambios sin commitear, los **guarda en un stash** antes de integrar.
4. Hace merge (o rebase) de `origin/dev`.
5. Si salió limpio, **devuelve tus cambios** al árbol y borra el stash.

Si hay conflictos, se detiene en ese repo, **lista los archivos afectados** y deja tus cambios sin commitear a salvo en el stash — nunca mezclados con el conflicto:

```
  ✗ svc-auth (feature/login) CONFLICTOS
    · src/shared.txt
    tus cambios sin commitear quedaron a salvo en el stash (`git stash list`)

✗ resuelve los conflictos en: svc-auth
  → edita los archivos, `git add` y `git commit` — luego repite `tg sync`
  → o descarta la integración con `git merge --abort`
```

---

### 6.4. `tg pr` — verificar `dev` y abrir la merge request en GitLab

```
tg pr                            # el repo donde estás
tg pr --all                      # una MR por repo, mismo título
tg pr --check                     # verificar conflictos y parar antes del push
tg pr --title "Refactor login"   # título explícito (si no, se pregunta)
tg pr --draft                     # crear como Draft
tg pr --target release/v2         # otra rama destino
```

Va en **dos fases**, y la primera es la que pediste: nunca se publica sin haber verificado `dev`.

**Fase 1 — verificación.** Por cada repo: hace `fetch` de `dev`, lo **integra en tu rama** y comprueba que quede limpio. Un repo queda bloqueado si:

| Situación                          | Motivo                                                      |
| ---------------------------------- | ----------------------------------------------------------- |
| conflictos con `dev`               | se listan los archivos; resuelve, commitea y repite         |
| archivos sin commitear             | `git commit` es tuyo por política del CLI                   |
| un merge a medias                  | hay que terminarlo antes                                    |
| estás en `dev`, o sin commits nuevos | no hay nada que publicar                                   |

Si algún repo queda bloqueado, **pregunta antes de publicar los demás** (un feature repartido entre microservicios normalmente debe entrar junto). `--yes` acepta automáticamente.

> **`--check` no es solo-lectura.** "Verificar" implica bajar `dev` y mergearlo de verdad en tu rama — es la única forma de saber si hay conflictos. `--check` hace eso y se detiene antes del push; el CLI te lo dice al final. Si quieres ver el plan sin tocar nada, usa `--dry-run`.

**Fase 2 — publicación.** Push con **push options de GitLab**, que crean la MR del lado del servidor:

```
git push -o merge_request.create \
         -o merge_request.target=dev \
         -o merge_request.title=... \
         -o merge_request.description=... \
         -o merge_request.remove_source_branch \
         --set-upstream origin feature/login
```

> **Por eso no necesitas `glab`, ni token, ni configurar nada.** Si puedes hacer push, puedes abrir la MR. El CLI lee la URL que GitLab devuelve y te la imprime:

```
  ✓ svc-auth MR creada
    https://gitlab.com/techgrow/back/svc-auth/-/merge_requests/77
```

Si el remoto no soporta push options, hace un push normal y te da la URL para crear la MR a mano.

Funciona igual con **GitLab self-hosted**, incluido por IP y HTTP plano (ej. `http://192.168.0.203/...`): el esquema del remoto se respeta tal cual, no se fuerza a `https`.

**Detalles que importan:**

- El **título** se deriva de la rama (`feature/TG-123_fix-auth` → `TG-123 fix auth`) y se pregunta con ese valor por defecto. El mismo título va a todos los repos.
- La **descripción** se arma con la lista de commits. Es de **una sola línea a propósito**: git rechaza el push si una push option contiene saltos de línea (`fatal: push options must not have new line characters`), así que los commits se unen con ` · `.
- Los archivos **sin trackear** no bloquean, pero se avisan — no irán en la MR:
  `⚠ 1 archivo(s) sin trackear NO irán en la MR (git add si hacen falta)`

`tg flow finish` es el mismo comando, por simetría con `tg flow init-feature`.

---

### 6.5. `tg park` / `tg resume` — dejar un feature a medias

El caso real: vas a la mitad de un feature en 6 repos, entra algo urgente, y dos semanas después no recuerdas ni en qué ramas estabas.

```
tg park                                    # guarda el trabajo en curso
tg park --name login --note "falta el guard" --to dev
tg parked                                  # ¿qué tengo pausado?
tg resume login                            # retomar (o `tg resume` y eliges)
tg park drop login                         # olvidar un pausado
```

**Trabajo sin terminar no significa "archivos sin guardar".** El caso más común es que el feature esté **todo comiteado** y lo que no puedas hacer todavía sea el merge (falta aprobación, dependencias, otra prioridad). `tg park` cubre las dos dimensiones y las reporta por separado:

- **commits sin mergear** — commits que ya hiciste y que la rama de integración aún no tiene.
- **cambios sin commitear** — lo que esté en el árbol de trabajo (se guarda en un stash).

Sin flags detecta los repos que tienen cualquiera de las dos cosas (o que simplemente están fuera de `dev`), te los muestra y guarda **la rama** de cada uno:

```
Repos con trabajo sin terminar
  › svc-organizacion  feature/programacion_v4 · 4 commit(s) sin mergear · 23 cambio(s) sin commitear
  › svc-tenant        feature/personalizacion · 3 commit(s) sin mergear
  › svc-usuarios      feature/personalizacion

Guardando `personalizacion`
  ✓ svc-organizacion  rama `feature/programacion_v4` · 4 commit(s) sin mergear · 23 cambio(s) sin commitear
  ✓ svc-tenant        rama `feature/personalizacion` · 3 commit(s) sin mergear
  ✓ svc-usuarios      rama `feature/personalizacion` · sin cambios pendientes
```

Con `--to dev` te deja los repos limpios y en `dev`, listos para lo urgente.

> Los commits sin mergear se cuentan contra `origin/dev` **tal como lo tengas fetcheado** — así el comando es instantáneo y funciona sin red. Si quieres el número exacto al día, un `tg sync --all` (o `tg git fetch --all`) antes.

**El CLI te lo recuerda solo.** Al abrir `tg` y al correr `tg status`:

```
⏸ Tienes 1 trabajo pausado:
   • login  ·  3 repos, 2 con cambios sin commitear  ·  hace 12 días  ·  "falta el guard"
  → retómalo con `tg resume`
```

**Al retomar**, vuelve a la rama de cada repo y restaura los cambios **con su estado exacto** — lo que estaba en el *staging area* vuelve al staging area.

#### Por qué es seguro dejarlo pausado semanas

- Se guarda el **sha del commit del stash**, no `stash@{0}`: los índices de la pila se corren en cuanto algo más hace stash, los sha no.
- Ese commit se **ancla en un ref** (`refs/tg-park/<nombre>`) dentro del repo, así que `git gc` no puede reclamarlo. Verificado: sobrevive a `git stash clear` + `git reflog expire --expire=now --all` + `git gc --prune=now --aggressive`.
- `resume` **nunca pisa** trabajo posterior: si empezaste otra cosa y tienes cambios sin commitear en otra rama, salta ese repo y te lo dice.
- Si un `resume` queda a medias, **el pausado se reduce a lo que falta**, así que basta repetir `tg resume <nombre>` cuando destrabes el repo. Solo se borra de la lista cuando todos los repos volvieron.

`parks.json` vive junto a `config.toml` (ej. `%APPDATA%\tg\parks.json`).

---

## 7. Otros módulos

### 7.1. Git Wrapper Multirepositorio

```
tg git [--all | --repos a,b,c] <operation> [args de git...]
```

Operaciones soportadas: `status`, `pull`, `fetch`, `push`, `stash`, `checkout`, `switch`, `branch`, `log`, `diff`.

Todo lo que va **después de la operación** se le pasa a git tal cual, sin necesidad de `--`:

```
tg git --all stash pop
tg git --all log --oneline -5
tg git --repos pos,tenant checkout dev
tg git --all push -u origin HEAD
```

> **El orden importa:** los flags de tg (`--all`, `--repos`, `--dry-run`) van **antes** de la operación, porque a partir de ahí todo se reenvía a git. Si los pones después, el CLI lo detecta y te escribe el comando corregido:
>
> ```
> $ tg git stash pop --all
> ✗ `--all` es un flag de tg, no de git, y va antes de la operación.
>   Escribe:  tg git --all stash pop
> ```

> **`git commit` está bloqueado a propósito.** Los commits deben hacerse manualmente, con la identidad y mensaje del desarrollador. Si lo invocas, el CLI lo rechaza con un mensaje claro.

En modo interactivo te pregunta el alcance (`Todos` / `Elegir algunos…`) — ver [6.1](#61-selección-de-repos-una-regla-para-todos-los-comandos).

En un script o CI **sin terminal interactiva**, cualquier comando que necesitaría preguntar falla de inmediato con el flag que le falta, en vez de quedarse colgado esperando teclas:

```
✗ hace falta elegir una opción pero no hay terminal interactiva.
  Usa flags: `--all`, `--repos <a,b>` (o `--yes` para las confirmaciones).
```

### 7.2. Flujo de desarrollo

| Comando                  | Rama base  | Resultado                          |
| ------------------------ | ---------- | ---------------------------------- |
| `tg flow init-feature`   | `dev`      | `feature/<slug>` en repos elegidos |
| `tg flow init-hotfix`    | a elegir   | `hotfix/<slug>`                    |
| `tg flow init-resolve-bug` | a elegir | `resolve-bug/<slug>`               |
| `tg flow finish`         | —          | verifica `dev` y abre las MR (= `tg pr`) |

El flujo es siempre: `git checkout <base>` → `git pull --ff-only` → `git checkout -b <prefix>/<slug>`.

### 7.3. Gestor de `.env`

```
tg env list   --repo <repo>
tg env switch --repo <repo> --example <archivo>
tg env audit  [--repos a,b]  [--strict]  [--show-orphans]
tg env doctor                              # alias de audit
```

Busca archivos `.env.example*` en el repo (raíz, `envs/`, `.envs/`).

**Regla de merge segura (`switch`):**

- Si la variable en el `.env.example` tiene un valor → se reemplaza en el `.env` base.
- Si la variable en el example está vacía (ej. `DB_PASSWORD=`) → se **conserva** el valor del `.env` base. Las claves privadas nunca se borran por accidente.
- Las variables que solo existen en el `.env` base se respetan tal cual.
- Antes de sobrescribir, se crea un backup `.env.bak`.

**Auditoría estricta (`audit` / `doctor`):**

Escanea **todos** los repositorios configurados y compara su `.env` activo contra la unión de claves declaradas en cualquier archivo `.env.example*` del mismo repo. La causa más común de que un microservicio no levante localmente es una variable que un compañero agregó al example y que tú aún no tienes:

```
[svc-pagos]
  ✗ Falta API_KEY_STRIPE en el repositorio de svc-pagos
  ✗ Falta WEBHOOK_SECRET en el repositorio de svc-pagos
```

Una variable se considera **faltante** si:

- No está en tu `.env` activo, **o**
- Está pero con valor vacío (un secreto que aún no llenaste).

Flags útiles:

- `--repos svc-pagos,app-portal` → audita solo esos repos.
- `--strict` → termina con código de salida ≠ 0 si hay faltantes (apto para CI / pre-commit).
- `--show-orphans` → reporta también variables que tienes en tu `.env` pero ningún example declara (basura potencial).

### 7.4. `tg up` — el centro de control

```
tg up                        # obligatorios + te pregunta qué opcionales añades
tg up --core                 # solo los obligatorios
tg up --all                  # todo
tg up --with pos,facturacion # obligatorios + esos dos
tg up --only pos             # exactamente ese (el resto ya está corriendo)
tg up pos                    # uno solo, en esta terminal (para depurar)
```

**Obligatorios:** `config`, `auth`, `gateway`, `usuarios`, `admin`, `bff` y `front`. Siempre entran. El resto se elige, y **la selección se recuerda** para la próxima vez:

| Opcional | Qué es | Puerto |
| -------- | ------ | ------ |
| `inventarios` `facturacion` `contabilidad` `pos` `organizacion` `reportes` | microservicios de negocio | 8081-8090 |
| **`storybook`** | el **Storybook de la librería** `tg-ui-angular` (`npm run storybook`) | 6006 |

`storybook` también responde a `lib`, `libreria`, `ui` y `sb`:

```
tg up --with storybook       # el stack + el Storybook de la librería
tg up --only lib             # solo el Storybook, sin levantar backend
```

#### El orden está garantizado

El orden de arranque es el orden en que están declarados los servicios en `services.rs`, y **no depende de cómo los pidas**: cualquier selección se reordena antes de arrancar. `config` y `auth` son *gates* — el resto no arranca hasta que responden su health check, porque todos se configuran y autentican contra ellos. `front` va último porque habla con todo lo anterior.

```
config :8071  ← gate (se espera)
auth   :8073  ← gate (se espera)
gateway, usuarios, inventarios, facturacion, contabilidad, pos, organizacion, reportes, admin, bff
front  :4200  ← el último
```

#### Una sola lista: el servicio y su repo son la misma fila

`tg up` es **el panel principal de trabajo**. El servicio y su repositorio son un mismo proyecto: se emparejan por su carpeta y se administran desde una sola pantalla. Git aparece como contexto del proyecto; las operaciones se escriben en el centro CLI integrado.

```
 tg  7/14 listos  ◐ 2  ✗ 1   │  ● 3 con cambios  ↑ 2  ↓ 1                        12m04s
╭ PROJECTS 6/14 ───────────────╮╭ SELECTED PROJECT ─────────────╮╭ COMMAND CENTER ─────╮
│ ● config                      :8071  ││ 2026-08-10 INFO  Started PosApplication     │
│   activo · 12s · dev                 ││ 2026-08-10 INFO  Tomcat started on port 8086│
│▎● pos              ↑2 ✎3 +1   :8086  ││ 2026-08-10 WARN  Retrying connection to auth│
│   activo · 38s · feature/login       ││                                             │
│ ◐ gateway                     :8072  ││                                             │
│   arrancando · dev                   ││                                             │
│ ▲ bff                         :8074  ││                                             │
│   terminó · exit 1 · dev             ││                                             │
│─ sin arrancar ───────────────────────││                                             │
│ · reportes                    :8090  ││                                             │
│   inactivo · dev                     ││                                             │
│─ solo repositorio ───────────────────││                                             │
│ ◇ bom                    ↑1          ││                                             │
│   repositorio · dev                  ││                                             │
╰──────────────────────────────────────╯╰─────────────────────────────────────────────╯
 ↑↓ proyecto   a arrancar   r reiniciar   s detener   b build   : comando CLI   t tareas   q salir
```

La pantalla tiene tres zonas estables: `PROJECTS` para navegar, `SELECTED PROJECT` para entender el contexto y `LIVE OUTPUT` para los logs. A la derecha quedan `COMMAND CENTER` y `ACTIVITY`, siempre visibles cuando el ancho lo permite. No hay vistas que desaparezcan detrás de pestañas.

Tres grupos, separados por divisores discretos: lo que está levantado arriba, lo que no has arrancado en medio, y al final los repositorios que **no** tienen servicio (el BOM, `svc-tenant`, herramientas) — para que no quede nada fuera de alcance.

`*` activo · `o` arrancando · `-` inactivo/detenido · `!` requiere atención · `#` solo repositorio

**Proyectos**

| Tecla | Qué hace |
| ----- | -------- |
| `↑` `↓` / `k` `j` | cambiar de proyecto (el panel derecho sigue al seleccionado) |
| `a` · `r` · `s` | arrancar · reiniciar · detener   ·   `S` `R` todos |
| `b` · `B` | compilar este · reinstalar el BOM y reiniciar lo activo |
| `C` · `X` | BOM desde cero · borrar todo lo compilado (preguntan) |
| `t` | abrir la paleta de tareas con búsqueda, detalle y ejecución sin parar el servicio |
| `o` · `e` | abrir su URL · abrir su carpeta |

#### Comandos CLI escritos en el panel

No hay atajos de Git ni pestaña Git. Pulsa `:` y escribe el comando normalmente. La paleta conoce el árbol real de `clap`, completa subcomandos y flags con `Tab`, y `?` muestra la ayuda exacta del comando actual. `up` no se permite para evitar paneles anidados.

```text
: status --all
: git --all status
: sync --repos auth,pos
: pr --all --check
```

También puedes escribir el prefijo `tg`, por ejemplo `tg status --all`. ↑/↓ recupera el historial y `Ctrl+N/Ctrl+P` cambia la sugerencia. El comando corre en segundo plano dentro de `ACTIVITY`, con stdout/stderr limpios, estado, duración y cancelación mediante `Ctrl+C` o `x`; el panel nunca se abandona.

#### Logs, actividad y tareas sin cambiar de vista

Los logs permanecen en `LIVE OUTPUT`. Los comandos aparecen en `ACTIVITY` y las tareas se lanzan desde el `COMMAND CENTER`; ejecutar una tarea no reemplaza ni oculta los logs del servicio.

| Tecla | Qué hace |
| ----- | -------- |
| *arrastrar con el ratón* | selecciona y **al soltar copia automáticamente** |
| `y` · `l` · `L` | copiar la salida · limpiarla · limpiar todos los logs |
| `/` | filtrar (enter aplica, esc quita) |
| `f` | seguir el final / scroll libre |
| rueda · `PgUp` `PgDn` · `Inicio` `Fin` | desplazar |
| `m` · `ctrl+l` | liberar el ratón · repintar la pantalla |
| `?` | la tabla completa de teclas; dentro de `:` abre la ayuda oficial del CLI |

#### Salir pregunta antes

`q`, `Esc` y `ctrl+c` **no salen directamente**: abren un diálogo que dice cuántos servicios se van a detener. Solo `s` confirma — ni siquiera `Enter` basta, porque el coste de un `q` accidental es volver a levantar el stack entero y esperar varios minutos. Cualquier otra tecla te deja donde estabas.

Las otras acciones caras (`C`, `X`) también preguntan, y ahí `Enter` sí vale. Los comandos escritos conservan el flujo normal del CLI, pero sus resultados permanecen en el panel.
#### Copiar seleccionando

Arrastra sobre el panel de logs y al soltar el botón el texto **ya está en el portapapeles** — no hay que pulsar nada más. La selección es por líneas, que es lo que se quiere con logs, y **respeta el filtro**: si filtraste por `ERROR` y seleccionas, copias solo esos errores, no lo que hay en medio.

Se usa `clip.exe` (viene con Windows, sin dependencias) con **UTF-16LE + BOM**. Piping UTF-8 hace que `clip` interprete los bytes en la code page de la consola y los acentos salen como `configuraciÃ³n`.

Como la TUI captura el ratón, la selección nativa del terminal queda desactivada mientras está abierta. Si la necesitas, `m` libera el ratón.

#### Detener de verdad

`mvn spring-boot:run` **bifurca una segunda JVM**. Matar solo el proceso de Maven deja la aplicación viva con el puerto ocupado — el clásico "lo paré pero 8086 sigue tomado". Al detener, `tg` mata **el árbol completo** (`taskkill /F /T`) y después comprueba el puerto; si algo sobrevivió, lo libera y lo dice en el log del servicio.

#### Por qué ahora arranca antes

Medido en tu máquina: **`mvn -v` tarda 16 s en frío y 3–6 s en caliente**. Es solo imprimir la versión: sobrecarga pura de arranque de Maven. El script de PowerShell hacía **15 invocaciones** (1 del BOM + 2 de `mvn clean compile` + 12 de `spring-boot:run`), o sea entre uno y cuatro minutos gastados antes de compilar nada.

| Antes (script) | Ahora (Rust) |
| -------------- | ------------ |
| `mvn clean compile` de config y auth, **además** del `spring-boot:run` que ya compila | se eliminó: 2 invocaciones de Maven y 2 compilaciones completas menos |
| BOM siempre reinstalado | se salta si ningún fuente es más nuevo que el jar compilado |
| un `Get-NetTCPConnection` por puerto + `Start-Sleep 800ms` por cada muerte | **una** lectura de la tabla de listeners y un sondeo corto que acaba cuando el puerto queda libre |
| health check cada 3 s con `Invoke-WebRequest` | sondeo propio cada 400 ms sobre TCP, sin dependencias |
| 12 PowerShell + 12 pestañas de Windows Terminal | ningún proceso intermedio |

#### Por qué `mvn` daba "program not found"

`std::process::Command` **no consulta `PATHEXT`**: busca el nombre literal y, en Windows, le añade `.exe`. Maven y npm se distribuyen como envoltorios batch (`mvn.cmd`, `npm.cmd`) y **no existe ningún `mvn.exe`**, así que `Command::new("mvn")` fallaba aunque `mvn` funcione en cualquier shell.

`modules/exe.rs` resuelve el programa contra el `PATH` probando `.cmd`, `.bat`, `.exe` y el nombre desnudo, y le pasa la ruta completa a `Command`. El resultado se cachea porque no puede cambiar durante la ejecución y se consulta en cada reinicio de servicio.

#### Consumo de memoria y CPU

- Los logs viven en **ring buffers acotados**: 1 500 líneas por servicio. Un servicio que lleva horas escribiendo ocupa lo mismo que uno que acaba de arrancar. Cuando se descartan líneas antiguas la cabecera lo dice.
- **Nada se clona para dibujar un fotograma.** Las líneas se renderizan como `&str` prestados directamente del ring buffer, y la lista de índices que pasan el filtro se **cachea** y solo se reconstruye cuando cambia el buffer o el filtro. La primera versión clonaba las 1 500 líneas dos o tres veces por fotograma — unas 90 000 allocaciones de `String` por segundo, y por eso iba a tirones.
- **El sondeo de salud corre en su propio hilo.** Sondear trece sockets en serie desde el bucle de dibujado congelaba la UI el tiempo que tardaran los sondeos.
- El repintado se hace por temporizador (~16 fps), no por línea de log: durante el arranque llegan miles de líneas por segundo y repintar en cada una quemaría CPU en fotogramas que nadie ve.
- Los límites de JVM (`-Xmx512m -Xms256m`) se aplican por servicio; el front, al ser Node, **no** recibe flags de JVM.

#### Modo heredado

`tg up --script` sigue usando el script de PowerShell con una pestaña de Windows Terminal por servicio. Se mantiene por si acaso, pero el modo nativo es el recomendado.

### 7.4.1. Opciones de `tg up`

```
tg up                        # todos, en orden de dependencias
tg up pos                    # solo uno, en la terminal actual
tg up --skip-build           # sin recompilar el BOM (el caso repetido, más rápido)
tg up --clean                # borra los `target` antes de arrancar
tg up --tenant               # ejecuta svc-tenant primero (migraciones/init)
tg up --native               # config server con perfil `native` (sin git)
tg up --max-heap 768 --min-heap 384
tg up --no-wt                # ventanas separadas en vez de pestañas de Windows Terminal
tg up --no-kill              # no matar lo que ya ocupa los puertos
tg up --background           # todo en jobs, sin abrir terminales
tg up --timeout 180          # más margen en el health check de config y auth
```

Orden de arranque: **BOM → (tenant) → config `8071` → auth `8073` → gateway `8072` → usuarios, inventarios, facturación, contabilidad, POS, organización, reportes, admin, BFF**. Espera el health check de config y auth (los demás dependen de ellos) y lanza el resto sin bloquear.

#### Por qué es un script y no código Rust

`tg up` **ejecuta `start-all-services.ps1` tal cual**: el mismo script probado que ya usabas, con su orden de arranque, límites de JVM, carga de `env/.env` por servicio, liberación de puertos y pestañas de Windows Terminal. Reescribirlo en Rust habría arriesgado diferencias sutiles de comportamiento sin ganar nada.

El script va **empotrado en el binario** (`include_str!`) y se materializa en `%APPDATA%\tg\scripts\` la primera vez, reescribiéndose solo cuando cambia. Consecuencias:

- No hay nada que instalar ni copiar: `tg up` funciona desde cualquier carpeta.
- El script no puede quedar desfasado respecto al CLI que lo lanza.
- **No edites la copia de `%APPDATA%`** — se sobreescribe. La fuente vive en `assets/` del repo de tg.

Frente a tu copia original tiene cuatro cambios, y ninguno toca la lógica de arranque:

| Cambio | Por qué |
| ------ | ------- |
| Parámetro `-RootPath` | El script ya no vive junto a los `svc-*`, así que la raíz se pasa desde `backend_root` de tu config en vez de deducirse de `$PSScriptRoot`. |
| Guarda si la raíz no existe | Falla en una línea clara en vez de intentar compilar 12 servicios inexistentes. |
| Switch `-NoWindowsTerminal` | `-UseWindowsTerminal:$false` **no liga** al invocar con `powershell -File`: los argumentos llegan como texto y `$false` no se convierte a switch. Sigue el mismo patrón que el `-NoKillExisting` que ya tenías. |
| `Wait-ForService` avanza siempre | Una respuesta que no fuera 200 y no lanzara excepción dejaba el bucle girando sin avanzar el contador. |

También se escribe con BOM UTF-8: Windows PowerShell 5.1 lee un script `-File` sin BOM como ANSI, y por eso los acentos salían como `LÃ­mites`.

### 7.5. `tg clean` — borrar los `target`

```
tg clean                     # todos los repos
tg clean --repos pos,bom     # solo algunos
tg clean --size              # además reporta cuánto se liberó
tg --dry-run clean --size    # ver qué se borraría, sin borrar
```

Implementado en Rust y en paralelo: en los 15 repos de TechGrow encuentra las **21 carpetas `target`** (incluidos los 8 módulos anidados del BOM) y las borra en **~0.2 s**.

- Encuentra los `target` de módulos anidados (`bom/common/target`), no solo el de la raíz.
- **Nunca desciende dentro de un `target`** que va a borrar, ni dentro de `.git` o `node_modules`.
- Idempotente: si no hay nada, lo dice y termina.
- El cálculo de tamaño es opcional (`--size`) porque obliga a recorrer cada archivo; por defecto solo cuenta carpetas, que es instantáneo.
- Si un borrado falla suele ser una JVM con un jar abierto: te lo dice y sugiere parar los servicios.

### 7.6. Velocidad

Contra un GitLab self-hosted, **un solo `git fetch` cuesta ~4 s de pura latencia**. Hacer 15 en fila cuesta más de un minuto, y eso dominaba el tiempo de casi todo. Medido en los 15 repos reales de TechGrow:

| Operación                    | Antes   | Ahora   |
| ---------------------------- | ------- | ------- |
| `tg git --all fetch`         | 1 m 12 s | **16 s** |
| `tg status` (15 repos)       | —       | 0.4 s   |

Cómo:

- **`fetch` en paralelo.** `sync` y `pr` traen todos los repos de golpe antes de empezar el trabajo local, y `tg git fetch` usa la misma vía. Un fetch no toca el árbol de trabajo, así que hacerlos a la vez es seguro.
- **Pool de trabajo, no lotes.** Con lotes fijos cada grupo espera a su miembro más lento; con una cola, un worker libre toma el siguiente repo de inmediato.
- **El trabajo local también.** `status`, el conteo de commits sin mergear y la inspección de repos van en paralelo — en Windows cada proceso git cuesta decenas de milisegundos y se acumulan.
- **Menos ruido, menos pulsaciones.** El menú no pregunta "¿algo más?", el `Resumen` no se imprime cuando solo hay un repo, y los alias cortos (`st`, `sy`, `mr`, `pk`, `re`, `g`) más `-l` reducen el tecleo del ciclo diario.
- **Lo que integra sigue siendo secuencial.** Merges, rebases y push van repo por repo: son locales y rápidos, y un conflicto tiene que reportarse de forma legible, no intercalado con otros 14 repos.

### 7.7. Modo Dry Run

Flag global `--dry-run`. Cuando está activo:

- **No** se ejecuta ningún comando de git.
- **No** se modifica ningún archivo `.env`.
- **No** se guarda la configuración.

En su lugar, cada acción se imprime con el prefijo amarillo `[DRY RUN]` indicando qué se haría y dónde. Ideal para auditar antes de tirar del gatillo.

```
tg --dry-run flow init-feature --name nueva-pantalla --all
tg --dry-run env switch --repo svc-auth --example .env.example.telepresence
```

---

## 8. Estructura del proyecto

```
src/
├── main.rs               · entrada, dispatch dry-run
├── cli.rs                · subcomandos clap (Config/Git/Status/Sync/Pr/Park/Flow/Env)
├── config.rs             · TOML, descubrimiento por prefijos, resolución de repos
├── context.rs            · estado por invocación (dry_run, --yes, cache config)
├── ui/
│   ├── print.rs          · saludo ASCII, banners, tablas, colored
│   ├── select.rs         · prompts inquire + resolución de repos por cwd
│   └── tui.rs            · centro de control de `tg up`: servicios, comandos y teclas (ratatui)
├── modules/
│   ├── git.rs            · runner multi-repo, snapshot paralelo, stash, merge
│   ├── gitcenter.rs      · estado Git informativo de los repositorios del panel
│   ├── gitlab.rs         · merge requests vía push options + URLs (con tests)
│   ├── park.rs           · store de trabajos pausados (con tests)
│   ├── services.rs       · registro de servicios y orden de arranque (con tests)
│   ├── supervisor.rs     · procesos, logs acotados, parada de árbol (con tests)
│   ├── ports.rs          · liberar puertos sin esperas fijas (con tests)
│   ├── health.rs         · sondeo de salud sin dependencias (con tests)
│   ├── scripts.rs        · script PowerShell heredado, empotrado (con tests)
│   ├── parallel.rs       · pool de trabajo genérico (con tests)
│   ├── state.rs          · memoria de selecciones (repos y servicios, con tests)
│   └── env_merge.rs      · parser de .env + merge (con tests)
└── commands/
    ├── interactive.rs    · loop del menú principal + aviso de pausados
    ├── config_cmd.rs     · asistente
    ├── git_cmd.rs        · wrapper git multi-repo
    ├── status_cmd.rs     · dashboard
    ├── sync_cmd.rs       · traer dev
    ├── pr_cmd.rs         · verificación + merge requests
    ├── park_cmd.rs       · park / parked / resume / drop
    ├── up_cmd.rs         · levanta los microservicios (con tests)
    ├── clean_cmd.rs      · borra los target (con tests)
    ├── flow_cmd.rs       · ramas feature/hotfix/resolve-bug + finish
    └── env_cmd.rs        · gestor de .env
```

---

## 9. Tests

```
cargo test
```

65 tests unitarios sobre la lógica que no depende de git:

- **`.env`** — preservación de valores vacíos, claves solo-en-base, append de nuevas, round-trip de comentarios.
- **GitLab** — normalización de remotos (`git@`, `ssh://` con puerto, https con credenciales, **HTTP plano de un GitLab self-hosted**), rechazo de rutas locales, extracción de la URL de la MR de la salida del remoto, títulos derivados de la rama, y la garantía de que **ninguna push option contiene saltos de línea** (git aborta el push si los tiene).
- **Park** — slugify, sugerencia de nombre a partir de las ramas, búsqueda por nombre exacto o parcial.
- **Estado** — descripción de la selección recordada (con truncado) y ausencia de selección.
- **Eco del comando** — que una selección completa se muestre como `--all` y una parcial como `--repos a,b`, y el entrecomillado de argumentos con espacios.
- **`tg up`** — traducción de flags a parámetros de PowerShell, que el script empotrado contenga los 13 directorios de servicio y todos los alias que ofrece el menú, y que **nunca** se emita la forma `:$false` (no liga a través de `-File`).
- **`tg clean`** — que encuentre los `target` anidados sin descender dentro de ellos ni de `.git`, y el formateo de bytes.
- **Pool paralelo** — orden de salida preservado y cada elemento procesado exactamente una vez.
- **Servicios** — que los obligatorios sean exactamente los siete acordados, que solo `config` y `auth` sean *gates*, que puertos y alias no se repitan, y que **cualquier orden de entrada se reordene al orden de arranque**.
- **Supervisor** — que el buffer de logs esté acotado y cuente lo descartado, que el front (Node) no reciba flags de JVM y el backend sí, que el perfil `native` solo toque `config`, y que un directorio inexistente se reporte en vez de romper.
- **Salud** — puerto cerrado, socket abierto que no habla HTTP, respuesta 200 y respuesta 503, cada uno contra un servidor de prueba real.
- **Puertos** — parseo de `netstat` en IPv4, IPv6 y loopback.
- **BOM** — que se considere desactualizado si falta el jar y al día si el jar es más nuevo que los fuentes.

#   t g - c l i  
 