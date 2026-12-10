# COR-07 (frente C) — `UpstreamProvider` y router multi-target

Estado: **diseño + esqueleto compilable**. El handler sigue usando la ruta legacy
(`transform` + `retry`); nada de este frente cambia el comportamiento en producción
todavía. Rama `wave3/c07-provider`, base `develop` = v0.29.1.

---

## 1. Contexto y alcance

NEXUS habla hoy dos dialectos de forma asimétrica:

- **OpenAI-compatible** (NIM, OpenAI, OpenRouter): camino real, cuerpo
  `OpenAIRequest` a `POST {base}/v1/chat/completions`.
- **Anthropic**: solo parcial. `UPSTREAM_<NAME>_TYPE=anthropic` cambia la inyección de
  `thinking`, el formato de tools y el reenvío de `anthropic-beta`/`anthropic-version`,
  pero el cuerpo se sigue serializando como `OpenAIRequest` y la URL sigue siendo
  `/v1/chat/completions` (`Config::get_upstream_url`). No existe passthrough real a
  `/v1/messages`.

Este frente define el límite que permite que cada dialecto sea dueño de su protocolo
sin duplicar la política (reintentos, permisos, breakers) en cada uno.

### Piezas existentes que este diseño integra

| Frente | Pieza | Dónde |
|--------|-------|-------|
| COR-25 | IR canónica de request Anthropic, round-trip sin pérdida, `IrLoss` explícito | `src/ir.rs` |
| COR-17 | Registro genérico `UPSTREAM_<NAME>_{BASE_URL,API_KEY,TYPE}` | `src/config.rs::parse_named_upstreams` |
| COR-18 | Health-check por dialecto, en paralelo, tras el bind | `src/health.rs::build_probe_request` |
| COR-24 | Capacidades por `(provider, model)` con procedencia | `src/capabilities.rs` |
| COR-09 | Effort por registro exacto de niveles soportados | `src/reasoning/activation.rs` |
| COR-14 | Matriz de campos aceptados por dialecto + headers Anthropic | `src/transform.rs::dialect_capabilities`, `src/proxy/headers.rs` |
| COR-20/26 | CB por modelo al terminar el stream; calibración con usage real | `src/proxy/streaming.rs`, `src/tokenizer.rs` |

---

## 2. Flujo actual, de punta a punta

### 2.1 Resolución de modelo y upstream

`proxy_handler` (`src/proxy/mod.rs`) llama a `transform::resolve_model_and_upstream`
para pre-resolver y luego a `transform::anthropic_to_openai`, que vuelve a resolver:

1. `MODEL_MAP_<claude_id>` exacto (`HashMap<String, ModelRoute>`).
2. Fallback por familia (`best_family_match`, Issue #105).
3. `REASONING_MODEL` / `COMPLETION_MODEL` / el id tal cual, contra upstream `default`.

`ModelRoute` es **1:1**: `{ upstream_name, target_model, thinking_mechanism }`. No hay
lista ordenada de targets por alias.

### 2.2 Auth

Se construye a mano en los dos bucles de envío (`retry.rs`, `resilient_send` y
`resilient_send_raw`):

- Siempre `Authorization: Bearer <key>` si hay key.
- Si el tipo del upstream es `Anthropic`, además `anthropic-beta` (betas del cliente
  fusionadas con el mínimo del proxy) y `anthropic-version`.

No hay abstracción de credenciales: la key viaja como `String` por toda la cadena y
los headers se recalculan por intento.

### 2.3 Envío

`reqwest::Client` compartido; URL de `Config::get_upstream_url` (siempre chat
completions); `json(&openai_req)`; `timeout(300s)` solo en no-streaming; HTTP/1.1
forzado en streaming (NIM manda GOAWAY en HTTP/2); `first_byte_timeout` envolviendo
`send()` en ambos caminos.

### 2.4 Reintentos y fallback

Un solo bucle por camino (streaming/no-streaming) con:

- CB por **modelo** (`CircuitBreakerMap`, clave = id de modelo).
- Semáforo por **modelo** (`ModelSemaphores`, clave = id de modelo) + límite de cola.
- Reintentos de transporte (3), de first-byte stall (2, backoff acotado).
- Clasificación en 3 capas → `Retryable` (backoff), `Fixable` (clamp de `max_tokens`,
  strip de tools), `Fatal`.
- `FALLBACK_MODELS` global (env, máx. 2, **mismo upstream**) ante 5xx/404/410/stall.
  Nunca ante 429 ni 401/403/400.
- Overflow-loop tracker y clamp preciso desde el mensaje del upstream.

### 2.5 Streaming

`create_sse_stream` mezcla en un solo generador: parseo SSE, traducción
OpenAI→Anthropic, keep-alives, transducer de razonamiento, firmas, intercepción de
`web_fetch`, escalado de tokens, métricas y resultado del CB. Es el punto más
entrelazado del repo (~1.500 líneas): extraerlo es el frente de reescritura, no este.

### 2.6 Clasificación de errores

`classify_error(UpstreamError)` (`src/proxy/classify.rs`): L0 campos tipados
(NIM/Anthropic/OpenAI), guarda de status (429/5xx), L1 patrones de contenido, L2 status.
`UpstreamError` ya se parsea desde cualquier dialecto (`error.type`, `error.param`,
`error.message`, errores anidados).

### 2.7 Métricas

`nexus_requests_total`, `nexus_upstream_requests_total`, `nexus_upstream_duration_seconds`,
`nexus_upstream_errors_total`, `nexus_upstream_tokens_total`,
`nexus_first_byte_timeout_total`, `nexus_model_capabilities` (COR-24),
`nexus_active_connections`. Etiquetas: `upstream_model` (sanitizado), `upstream_name`,
`error_class`, `kind`, `source`.

### 2.8 Headers

- Éxito: `x-nexus-upstream-model`, `x-nexus-effort-effective`, headers de capacidades
  (`x-nexus-context-*`, `x-nexus-max-output`, `x-nexus-catalog-*`),
  `x-ratelimit-remaining`, `x-ratelimit-queue-depth`.
- Error: `x-should-retry`, `retry-after`.

### 2.9 Limitaciones para multi-target

1. Un alias → un target; el fallback es global, del mismo upstream y sin orden por
   salud/coste/latencia/peso.
2. CB y semáforo se comparten entre upstreams que sirvan el mismo id de modelo.
3. No hay rate limit local por upstream (solo se clasifica el 429 del upstream).
4. Auth, encoding y decodificación viven en `retry.rs`/`streaming.rs`, no en el dialecto.
5. El passthrough Anthropic real no existe.
6. Los headers no dicen qué target sirvió ni cuántos fallbacks hubo.

---

## 3. Diseño: el trait y los tipos canónicos

### 3.1 Forma elegida

```rust
pub trait UpstreamProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn upstream_type(&self) -> UpstreamType;
    fn endpoint(&self) -> String;
    fn auth(&self, credentials: &Credentials<'_>) -> HeaderMap;
    fn capabilities(&self, model: &str) -> ProviderCapabilities;
    fn encode(&self, request: &CanonicalRequest) -> Result<CanonicalPayload, ProviderError>;
    fn send<'a>(
        &'a self,
        request: &'a CanonicalRequest,
        credentials: &'a Credentials<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, ProviderError>> + Send + 'a>>;
    fn decode_stream(
        &self,
        response: UpstreamResponse,
    ) -> BoxStream<'static, Result<CanonicalEvent, ProviderError>>;
    fn classify_error(&self, status: u16, body: &str) -> ErrorClass;
}
```

Tipos canónicos:

```rust
pub struct CanonicalRequest {
    pub ir: IrRequest,              // COR-25: payload portable
    pub target: TargetKey,          // { upstream, model }
    pub stream: bool,
    pub thinking: ThinkingRequest,  // decisión ya resuelta por el router
    pub max_output_tokens: Option<u32>, // clamp del pre-check (COR-24)
}

pub struct ThinkingRequest {
    pub mechanism: ThinkingMechanism, // COR-18: cómo acepta el hint este target
    pub policy: EffortPolicy,         // COR-09
    pub client_effort: Option<String>,
    pub client_thinking: Option<serde_json::Value>,
    pub budget_tokens: Option<u32>,
}

pub enum CanonicalEvent {
    MessageStart { usage: IrUsage },
    BlockStart { index: u32, block: CanonicalBlock },
    BlockDelta { index: u32, delta: CanonicalDelta },
    BlockStop { index: u32 },
    MessageDelta { stop_reason: Option<String>, usage: IrUsage },
    MessageStop,
    Ping,
    Error { error_type: String, message: String },
}

pub enum EffortPolicy { Inherit, Force(String), MaxSupported }
```

### 3.2 Alternativas discutidas

#### Trait object vs enum estático vs genéricos

| Variante | Pros | Contras |
|----------|------|---------|
| **`dyn UpstreamProvider`** (elegida) | Registro abierto desde config (COR-17); `Arc<dyn>` heterogéneo; un solo dispatch por request | `send` no es dyn-compatible con AFIT → box del future (1 alloc/request) |
| Enum `ProviderKind` | Sin alloc, match exhaustivo, todo inline | Cada provider nuevo toca todos los matches; no expresa un registro abierto; los providers con estado distinto (client vs no client) ensucian el enum |
| Genéricos `P: UpstreamProvider` | Monomorfización, cero coste | El router sostiene una mezcla heterogénea de targets: acabaría en enum o en `dyn` igualmente |
| `async_trait` | Sintaxis limpia | Dependencia nueva; oculta el mismo box; AFIT estable no necesita el macro |

Decisión: **trait object con futures boxeados a mano**. El coste es una asignación
por intento frente a varias asignaciones de JSON/SSE que ya hace el proxy; la
extensibilidad desde config pesa más. Si un perfil caliente lo justifica, el enum
estático puede convivir como fast path para los dos dialectos actuales.

#### Dónde vive la IR

| Variante | Veredicto |
|----------|-----------|
| **`CanonicalRequest` contiene `IrRequest`** (elegida) | El IR ya es sin pérdida para Anthropic y reporta `IrLoss` para el resto; el provider baja IR→dialecto sin re-parsear wire types |
| Mantener `AnthropicRequest` wire | Cada provider re-parsea y duplica la conversión; se pierde el punto único de preservación de bloques |
| Tipos wire del provider dentro del trait | El IR dejaría de ser el contrato; los adaptadores no podrían reportar pérdidas de forma uniforme |

Decisión: el IR es el payload; `ThinkingRequest` y el target quedan **fuera** del IR
porque son política de routing, no datos del wire.

#### Capacidades

Se separan dos cosas que hoy viven mezcladas:

- `ProviderCapabilities`: hechos del dialecto (`dialect`, `auth`, `streaming`) +
  la entrada COR-24 `(provider, model)` + niveles de effort COR-09.
- El registro COR-24 sigue siendo la única fuente de contexto/max output/precio; el
  provider no inventa números cuando no hay entrada (`None` = desconocido).

#### Errores

`classify_error` devuelve el `ErrorClass` existente en vez de un enum nuevo del
provider: la política de backoff ya vive ahí y el router decide con ella. El provider
solo interpreta su dialecto (status/body) y puede refinar sobre `classify_shared`.

#### Auth

`auth(&Credentials)` devuelve headers; el provider no guarda secretos (viven en
config) y `Credentials` tiene `Debug` redactado. El dialecto OpenAI emite solo
`Authorization`; el Anthropic reutiliza `ClientHeaders` (COR-14) para betas/version.

#### Contrato de `send`

- Un solo intento HTTP. Reintentos, fallback, permisos, CB y rate limit: router.
- Un status no-2xx es `Ok(UpstreamResponse)`; solo transporte/build son `Err`.
- Sin timeout total (streams infinitos): el executor aplica first-byte y chunk timeout.
- `decode_stream` solo se llama con respuestas 2xx y **siempre** termina el stream
  canónico con `MessageStop` (incluso truncado) o entrega `Err`.

---

## 4. Router multi-target

### 4.1 Modelo de datos

```rust
pub struct TargetSpec {
    pub key: TargetKey,   // { upstream, model }
    pub weight: u32,      // reparto relativo
    pub cost_rank: u32,   // menor = más barato
    pub order: u32,       // posición declarada
}
pub struct TargetRuntime {
    pub spec: TargetSpec,
    pub health: HealthState,    // Healthy | Degraded | Open
    pub latency_ms: Option<u64>, // EWMA; None = nunca medido
    pub in_flight: u32,
}
```

### 4.2 Orden de intentos

Clave de orden total y determinista:

```
(health_rank, cost_rank, latency (None último), Reverse(weight), order)
```

- `Open` va **último pero no se descarta**: el breaker puede admitir una sonda
  half-open (COR-20).
- Latencia desconocida (`None`) va después de cualquier latencia medida: no tener
  dato no convierte a un target en el más rápido. Al arrancar, todos son `None` y
  desempatan coste/peso/orden.
- La salud de runtime hoy no existe como registro: `health.rs` (COR-18) solo loguea al
  arrancar. Alimentar `TargetRuntime` requiere un store de salud → otro frente.

### 4.3 Permits por upstream+modelo

Hoy `acquire_model_permit` usa el id de modelo como clave. Basta pasar
`TargetKey::permit_key()` (`"upstream:model"`) para que dos upstreams con el mismo
modelo no compartan semáforo. **No hace falta tocar `concurrency.rs`.**
Concurrencia por upstream (suma de modelos) sería un segundo semáforo con clave de
upstream; se documenta, no se implementa.

### 4.4 Rate limit por upstream

No existe. Propuesta: token bucket por upstream (`UPSTREAM_<NAME>_RPM`/`TPM`),
alimentado además por los 429 observados (feedback de `rate_limit.rs`). Depende del
frente de configuración y de la reescritura del handler; no se implementa aquí.

### 4.5 Circuit breaker por target

`CircuitBreakerMap` ya es un mapa acotado por string: usar `permit_key()` da CB por
target sin cambios estructurales. Riesgo: el tope de 256 entradas hoy es por modelo;
con targets pasa a ser por par (sigue acotado por configuración, no por cliente).

### 4.6 Reintento dentro del target y salto al siguiente

La política queda como función pura (implementada y testeada):

```rust
pub enum RouteAction {
    RetrySameTarget { base_delay_ms: u64 },
    TryNextTarget,
    GiveUp,
}
pub fn decide_after_failure(
    status: u16, class: &ErrorClass, attempt: u32, has_next_target: bool,
) -> RouteAction;
```

Reglas (paridad con `retry.rs`):

- Señal de disponibilidad (5xx/404/410/stall) y hay siguiente target → **salto
  inmediato**; no se quema el presupuesto de reintentos en un target muerto.
- `Retryable` sin siguiente target → reintento con backoff hasta `max_retries`.
- `Fixable` → reintento para clampear/corregir; agotado, `GiveUp` (otro target no
  arregla un request mal formado).
- `Fatal` 401/403/400/overflow → `GiveUp`; 404/410 → siguiente target.
- Breaker abierto → `decide_on_open_breaker(has_next)`.

El jitter lo aplica el executor (la función es determinista para testearse).

### 4.7 Headers

`AttemptHeaders::insert(&mut HeaderMap)`:

| Header | Valor |
|--------|-------|
| `x-nexus-target` | nombre del upstream que sirvió |
| `x-nexus-upstream-model` | modelo real enviado (Issue #75) |
| `x-nexus-fallback-count` | targets saltados antes del que sirvió |
| `x-nexus-effort-effective` | effort final tras `EffortPolicy::resolve` |

`x-nexus-target` es el upstream, porque el modelo ya lo expone
`x-nexus-upstream-model`; si se quiere un identificador único de target, se puede
pasar a `upstream/model` en un cambio de una línea. Valores no representables como
header se omiten (nunca panic).

### 4.8 Configuración propuesta (no cableada)

- `MODEL_MAP_<id>=upstream:model` sigue funcionando 1:1 (compatibilidad).
- `MODEL_TARGETS_<id>=upstream:model,upstream2:model2` (nueva, orden de intento).
- Pesos/coste: campo de política en runtime; sintaxis diferida (los model ids pueden
  contener `:` y `,` es raro pero no imposible).
- `parse_target_list` ya implementa el split por coma y por **primer** colon (misma
  regla que COR-05), con tests. `Config` todavía no lo lee.

### 4.9 Qué es implementable ya y qué depende de otros frentes

**Ya (en este esqueleto):**

- `TargetKey` + `permit_key` (permits/CB sin cambios en `concurrency.rs`).
- Orden determinista por salud/coste/latencia/peso.
- Parser de lista de targets.
- Decisión de reintento/fallback/breaker.
- Headers de intento.
- `ProviderRegistry` desde el registro genérico COR-17.
- Superficie pura de cada provider (endpoint, auth, capacidades COR-24/COR-09,
  clasificación compartida) y `EffortPolicy` con `Inherit`/`Force`/`MaxSupported`.

**Depende de otros frentes:**

- Leer `MODEL_TARGETS_*` y recargarlo en caliente → frente de configuración.
- Passthrough Anthropic real y matriz completa de adaptadores → frente de adaptadores
  (COR-25); `ir::round_trip_anthropic` ya es el ladrillo.
- Extraer el emisor SSE Anthropic y la intercepción de `web_fetch` del handler →
  frente de reescritura del handler.
- Rate limit por upstream y store de salud de runtime → trabajo nuevo.
- Cambiar semáforos/CB a clave compuesta y etiquetar métricas por target → tocar el
  handler (pequeño pero invasivo).
- Passthrough de `anthropic-beta` en el dialecto nativo → ya resuelto en
  `proxy::headers`, reutilizado por el provider Anthropic.

---

## 5. Esqueleto implementado

```
src/provider/
  mod.rs               trait, tipos canónicos, registry, helpers compartidos
  openai_compat.rs     dialecto Chat Completions (real salvo matriz completa)
  anthropic.rs         dialecto Messages (stub de payload)
  router.rs            política multi-target
  provider_test.rs     contrato cruzado entre providers
  openai_compat_test.rs encode/decode/send
  router_test.rs       orden, parser, headers, decisiones
```

Real en `OpenAiCompatProvider`:

- `endpoint` (`/v1/chat/completions`), `auth` Bearer, `capabilities` (COR-24 +
  COR-09), `classify_error` (clasificador compartido).
- `encode` para el subconjunto del esqueleto: system (bloques consolidados) y texto
  plano usuario/asistente; `chat_template_kwargs` según mecanismo; `reasoning_effort`
  resuelto por `EffortPolicy` contra el registro exacto; `stream_options.include_usage`.
  Cualquier otro bloque → `ProviderError::Unsupported` con el tipo de bloque, sin
  volcar su contenido.
- `send`: un intento real con reqwest; HTTP/1.1 en streaming; cuerpo buffered o
  streaming; sin timeout total.
- `decode_stream`: buffered (respuesta completa) e incremental (SSE con `SseParser`
  reutilizado), texto/razonamiento/tool calls/usage, terminación garantizada.

Stub en `AnthropicPassthroughProvider`:

- Reales: `endpoint` (`/v1/messages`), `auth` (`x-api-key` + versión + betas COR-14),
  `capabilities`, `classify_error`.
- `encode`/`send`/`decode_stream` → `ProviderError::Unsupported` (el passthrough es
  otro frente). `ir::round_trip_anthropic` queda listo para conectarlo.

---

## 6. Tests

- **Contrato cruzado** (`provider_test.rs`): ids distintos, endpoints por dialecto,
  auth (Bearer vs x-api-key, nunca ambos), redacción de credenciales, capacidades
  provider-scoped, clasificación compartida, overflow estructurado → `Fixable`,
  stub con errores tipados, registry COR-17 por tipo de upstream, headers de intento.
- **OpenAI-compatible** (`openai_compat_test.rs`): lowering de texto, system
  consolidado, effort por registro exacto, mecanismo de thinking, cap del pre-check,
  rechazo explícito de bloques fuera del subconjunto, decode buffered, SSE partido
  entre chunks, stream truncado termina en `MessageStop`, chunk inválido tipado,
  `send` con wiremock (un intento, auth correcta) y no-2xx devuelto como `Ok`.
- **Router** (`router_test.rs`): orden por salud/coste/latencia/peso/orden,
  determinismo, `Open` al final, parser de targets con `:` en el modelo, claves de
  permit por upstream+modelo, y toda la tabla de decisiones de fallo.
- **Effort** (`activation.rs`): `MaxSupported`, `Inherit`, `Force` y el invariante
  "nunca se envía un nivel no soportado".

Total nuevo: 44 tests del módulo provider + 4 de effort. El resto de la suite no se
toca.

---

## 7. Qué falta

1. Reescribir el handler para resolver una **lista** de targets y ejecutar el router
   asíncrono (permits → CB → provider.send → decode → emisor), preservando paridad con
   `retry.rs` (first-byte, clamp, tool-schema strip, overflow loop).
2. Extraer el emisor Anthropic (SSE) del handler y ampliar `CanonicalEvent` para las
   señales que hoy solo existen ahí: `signature_delta`, keep-alive,
   `web_fetch` server-tool, guarda de turno vacío.
3. Matriz completa de adaptadores IR→dialecto (tools, imágenes, tool_result
   estructurado, bloques desconocidos, cache_control) con `IrLoss` explícito.
4. Passthrough Anthropic real (`/v1/messages`) y decisión de opt-in por upstream
   (cambiar la URL actual es un cambio de comportamiento).
5. Config multi-target + pesos/coste y hot reload.
6. Rate limit por upstream y store de salud de runtime para el orden.
7. Clave compuesta en semáforos/CB y etiquetas `target` en métricas.

---

## 8. Gate y riesgos

**Gate:** `task check` (fmt-check + clippy `-D warnings` + `cargo test`) verde con
`CARGO_TARGET_DIR` local al worktree y `CARGO_BUILD_JOBS=1`.

**Riesgos:**

- **Paridad de comportamiento**: `retry.rs` acumula correcciones empíricas; sustituirlo
  sin tests de paridad puede reintroducir bugs (429 sin backoff, 200 degenerado, stall).
  Mitigación: el router solo decide; el executor legacy se conserva hasta paridad.
- **Streaming**: `CanonicalEvent` todavía no cubre firmas, keep-alive ni server tools;
  migrar antes de ampliarlo rompería el turno de CC.
- **Passthrough Anthropic**: cambiar la URL viva altera el comportamiento actual de
  upstreams tipo `anthropic`; debe ser opt-in y probarse con wiremock. Hoy
  `UPSTREAM_<NAME>_TYPE=anthropic` solo cambia la inyección de `thinking`/headers y se
  sigue posteando a `/v1/chat/completions`, así que algunos despliegues pueden tener
  ese tipo puesto sobre un endpoint que en realidad es OpenAI-compatible: el registry
  no debe asumir Messages solo por el tipo hasta migrarlo.
- **Cardinalidad**: etiquetas por target acotadas por config; nunca por id de cliente.
- **Código muerto**: el esqueleto vive bajo `#![allow(dead_code)]` hasta la integración;
  el `allow` debe retirarse en el mismo PR que cablee el handler.
- **Boxing**: una asignación por `send`; despreciable frente al coste actual, revisable
  con un enum fast-path si se mide.
- **`ErrorClass` es pub(crate) y stringly**: el límite provider→router depende de un
  tipo interno; si el provider se vuelve librería, hará falta un error tipado propio.
