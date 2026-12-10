# COR-07 · Adaptadores OpenAI (Chat Completions y Responses) · frente B

> Rama `wave3/c07-adapters`, base `develop` = v0.29.1.
> Alcance: fidelidad de los adaptadores **OpenAI Chat Completions** y **OpenAI Responses**.
> Fuera de alcance de este frente: el passthrough Anthropic (frente A) y el enrutado de
> proveedores (frente C). No se toca ninguno de los dos.

## 1. Método

La fidelidad no se declara, se enumera. Este frente aplica "fuerza bruta" en el sentido de
enumeración completa y pruebas diferenciales:

1. **Vocabulario exhaustivo** de los tres dialectos, como constantes en
   `src/adapters/mod.rs` (Anthropic, Chat, Responses) y listas de ítems de entrada/salida/SSE.
2. **Matriz de compatibilidad como dato**: una fila por (ítem Anthropic, dialecto, dirección)
   con fidelidad `Exacta | Aproximada | Pérdida` y una justificación. Los tests fallan si un
   ítem del vocabulario no tiene fila, si hay celdas duplicadas o si una pérdida no explica
   qué se pierde.
3. **Partición mapped/dropped** de cada lista de campos de los dialectos OpenAI: un campo
   nuevo sin decisión rompe el test `every_dialect_field_is_explicitly_mapped_or_dropped`.
4. **Fixtures dorados** (request, respuesta y SSE) para Chat y Responses, comparados contra
   los adaptadores reales.
5. **Pérdidas explícitas**: ninguna adaptación descarta información sin producir un
   `AdapterLoss` con etiqueta acotada para la métrica `nexus_adapter_losses_total`.

## 2. Vocabulario Anthropic Messages

Enumerado en `src/adapters/mod.rs`:

- **Request**: `text`, `image`, `document`, `thinking`, `redacted_thinking`, `tool_use`,
  `server_tool_use`, `tool_result`, `web_search_tool_result`, `web_fetch_tool_result`,
  `code_execution_tool_result`, `search_result`, `container_upload`, `system`, `tools`,
  `tool_choice`, `metadata`, `cache_control`, `thinking.config`, `output_config.format`,
  `output_config.effort`, `context_management`, `stop_sequences`, `top_k`, `temperature`,
  `top_p`, `stream`.
- **Response**: los mismos bloques de salida más `stop_reason`, `stop_sequence` y los campos
  de `usage` (`input_tokens`, `output_tokens`, `cache_creation_input_tokens`,
  `cache_read_input_tokens`, `cache_creation`, `server_tool_use`, `service_tier`, `speed`,
  `inference_geo`, `iterations`).
- **Stream**: `message_start`, `content_block_start`, `content_block_delta`,
  `content_block_stop`, `message_delta`, `message_stop`, `ping`, `error`; deltas
  `text_delta`, `input_json_delta`, `thinking_delta`, `signature_delta`, `citations_delta`.
- **Stop reasons**: `end_turn`, `max_tokens`, `stop_sequence`, `tool_use`, `pause_turn`,
  `refusal`.

El modelo de bloques del IR (`src/ir.rs`) ya preserva `tool_result` estructurado y bloques
desconocidos verbatim; este frente añade la capa de decisión por dialecto encima.

## 3. Vocabulario OpenAI Chat Completions

Listas en `CHAT_REQUEST_FIELDS`, `CHAT_MESSAGE_FIELDS`, `CHAT_CONTENT_PART_TYPES`,
`CHAT_RESPONSE_FIELDS`, `CHAT_CHOICE_FIELDS`, `CHAT_USAGE_FIELDS` y
`CHAT_STREAM_DELTA_FIELDS`, cada una partida en `*_MAPPED` / `*_DROPPED`.

- **Request**: `model`, `messages`, `max_tokens`, `max_completion_tokens`, `temperature`,
  `top_p`, `stop`, `stream`, `stream_options`, `tools`, `tool_choice`,
  `parallel_tool_calls`, `response_format`, `top_k` (NIM/vLLM), `metadata` (dialecto
  Anthropic), `chat_template_kwargs` (NIM), `reasoning_effort`, `thinking`, `context_management`,
  `service_tier`, `prompt_cache_key`, `prompt_cache_retention`, `user`, `seed`, `n`,
  `logprobs`, `top_logprobs`, `presence_penalty`, `frequency_penalty`, `logit_bias`,
  `modalities`, `audio`, `prediction`, `web_search_options`, `store`, `safety_identifier`.
- **Mensajes**: roles `system`, `developer`, `user`, `assistant`, `tool`, `function`; campos
  `content` (string o partes), `tool_calls`, `tool_call_id`, `name`, `refusal`, `audio`,
  `function_call` (legacy), `reasoning_content`, `reasoning`.
- **Partes**: `text`, `image_url`, `input_audio`, `file`, `refusal`.
- **Respuesta**: `id`, `object`, `created`, `model`, `choices`, `usage`, `service_tier`,
  `system_fingerprint`; por choice `index`, `message`, `finish_reason`, `logprobs`; usage
  `prompt_tokens`, `completion_tokens`, `total_tokens`, `prompt_tokens_details`,
  `completion_tokens_details`.
- **Finish reasons**: `stop`, `length`, `tool_calls`, `content_filter`, `function_call`.
- **Stream**: chunks `delta` con `role`, `content`, `tool_calls`, `function_call`, `refusal`,
  `reasoning_content`, `reasoning`; chunk final de usage; terminador `[DONE]`.

## 4. Vocabulario OpenAI Responses

- **Request**: `model`, `input`, `instructions`, `max_output_tokens`, `temperature`, `top_p`,
  `stream`, `tools`, `tool_choice`, `parallel_tool_calls`, `reasoning`, `text`, `truncation`,
  `metadata`, `store`, `include`, `previous_response_id`, `conversation`, `prompt_cache_key`,
  `service_tier`, `background`, `max_tool_calls`, `top_logprobs`.
- **Ítems de entrada**: `message`, `function_call`, `function_call_output`, `reasoning`,
  `item_reference`, `web_search_call`, `file_search_call`, `code_interpreter_call`,
  `computer_call`, `computer_call_output`, `image_generation_call`, `mcp_call`,
  `mcp_approval_request`, `mcp_approval_response`, `local_shell_call`,
  `local_shell_call_output`, `custom_tool_call`, `custom_tool_call_output`.
- **Partes de mensaje**: `input_text`, `input_image`, `input_file`, `input_audio`,
  `output_text`, `refusal`.
- **Ítems de salida**: `message`, `function_call`, `reasoning`, `web_search_call`,
  `file_search_call`, `code_interpreter_call`, `computer_call`, `image_generation_call`,
  `mcp_call`, `mcp_list_tools`, `mcp_approval_request`, `local_shell_call`, `custom_tool_call`.
- **Usage**: `input_tokens`, `input_tokens_details.cached_tokens`, `output_tokens`,
  `output_tokens_details.reasoning_tokens`, `total_tokens`.
- **Status**: `completed`, `failed`, `incomplete`, `in_progress`, `cancelled`;
  `incomplete_details.reason` ∈ {`max_output_tokens`, `content_filter`}.
- **SSE**: los 42 eventos de `RESPONSES_STREAM_EVENTS`, clasificados por
  `responses::classify_event` en consumidos, ignorados a propósito o desconocidos.

## 5. Modelo de fidelidad

| Nivel | Significado |
|---|---|
| **Exacta** | El destino transporta la misma información, campo a campo o con un rename 1:1. |
| **Aproximada** | La información sobrevive con otra forma (reasoning → texto `<previous_reasoning>`, imagen de `tool_result` → mensaje de usuario posterior, anotación → nota). |
| **Pérdida** | El destino no puede transportarlo. Siempre va acompañada de un `AdapterLoss` explícito. |

`AdapterLoss` (en `src/adapters/mod.rs`) es un enum *value-free*: nombra qué se perdió,
nunca el payload, así que es seguro para logs y para etiquetas de métricas. Cada variante
tiene `label()` acotada (`tool_result_image`, `thinking_signature`, ...) y `describe()`.

## 6. Matriz de compatibilidad

Generada desde `MATRIX` (la tabla del código es la fuente de verdad; este documento la
reproduce). `E` = exacta, `A` = aproximada, `L` = pérdida. La matriz describe la **mejor
representación que el adaptador implementa** (cableada o prototipada); la sección 7
distingue qué está cableado hoy en el camino vivo.

#### Request · Anthropic → OpenAI · Chat Completions

| Ítem Anthropic | Fidelidad | Contraparte OpenAI | Nota |
|---|---|---|---|
| `text` | Exacta | message.content (text part) | one text part per block |
| `image` | Exacta | image_url content part | base64 data URL |
| `document` | Aproximada | file content part / text | text documents become text; binary needs the file part |
| `thinking` | Aproximada | text part <previous_reasoning> | no native thinking input; content kept, signature dropped |
| `redacted_thinking` | Pérdida | — | opaque Anthropic state |
| `tool_use` | Exacta | assistant.tool_calls[] | arguments serialized as JSON |
| `server_tool_use` | Aproximada | text note | no server-tool input item |
| `tool_result` | Aproximada | tool message | text kept; images and is_error need special handling |
| `web_search_tool_result` | Aproximada | text note | result payload lowered to text |
| `web_fetch_tool_result` | Aproximada | text note | result payload lowered to text |
| `code_execution_tool_result` | Aproximada | text note | stdout/stderr lowered to text |
| `search_result` | Aproximada | text note | title + source + content as text |
| `container_upload` | Pérdida | — | no container concept |
| `system` | Exacta | system message | blocks joined; last cache breakpoint kept for cache-capable dialects |
| `tools` | Exacta | tools[type=function] | provider tools fail closed or lower to notes |
| `tool_choice` | Exacta | tool_choice + parallel_tool_calls | auto/any/tool/none translated |
| `metadata` | Pérdida | — | not accepted by Chat Completions |
| `cache_control` | Pérdida | — | no explicit breakpoints; provider caching is automatic |
| `thinking.config` | Aproximada | chat_template_kwargs / reasoning_effort | mechanism-dependent activation |
| `output_config.format` | Exacta | response_format | json_schema translated |
| `output_config.effort` | Aproximada | reasoning_effort | only for exact capability entries |
| `context_management` | Pérdida | — | Anthropic-only |
| `stop_sequences` | Exacta | stop | string array |
| `top_k` | Aproximada | top_k | only NIM/OpenRouter accept it |
| `temperature` | Exacta | temperature |  |
| `top_p` | Exacta | top_p |  |
| `stream` | Exacta | stream + stream_options | include_usage requested |

#### Request · Anthropic → OpenAI · Responses

| Ítem Anthropic | Fidelidad | Contraparte OpenAI | Nota |
|---|---|---|---|
| `text` | Exacta | message content input_text |  |
| `image` | Exacta | input_image | data URL |
| `document` | Exacta | input_file | base64 PDF or text |
| `thinking` | Aproximada | assistant message text | reasoning item needs OpenAI-encrypted content; lowered to text |
| `redacted_thinking` | Pérdida | — | opaque Anthropic state |
| `tool_use` | Exacta | function_call item | call_id + name + arguments |
| `server_tool_use` | Aproximada | text note / web_search_call | built-in tool items only when the tool exists |
| `tool_result` | Aproximada | function_call_output item | text and images exact; is_error has no field |
| `web_search_tool_result` | Aproximada | text note | encrypted payload missing |
| `web_fetch_tool_result` | Aproximada | text note | no web_fetch input item |
| `code_execution_tool_result` | Aproximada | text note | no code_interpreter input item for history |
| `search_result` | Aproximada | text note |  |
| `container_upload` | Pérdida | — | no container concept |
| `system` | Exacta | instructions | joined; cache breakpoints dropped |
| `tools` | Exacta | flat function tools | built-ins for web_search |
| `tool_choice` | Exacta | tool_choice | auto/required/function/none |
| `metadata` | Exacta | metadata |  |
| `cache_control` | Pérdida | — | automatic caching; no explicit breakpoint |
| `thinking.config` | Aproximada | reasoning.effort | effort/summary, no budget |
| `output_config.format` | Exacta | text.format json_schema |  |
| `output_config.effort` | Aproximada | reasoning.effort | capability-dependent |
| `context_management` | Pérdida | — | Anthropic-only |
| `stop_sequences` | Pérdida | — | Responses API has no stop parameter |
| `top_k` | Pérdida | — | not a Responses field |
| `temperature` | Exacta | temperature |  |
| `top_p` | Exacta | top_p |  |
| `stream` | Exacta | stream | SSE event names differ |

#### Response · OpenAI → Anthropic · Chat Completions

| Ítem Anthropic | Fidelidad | Contraparte OpenAI | Nota |
|---|---|---|---|
| `text` | Exacta | message.content | string or text parts |
| `thinking` | Aproximada | reasoning_content / reasoning | synthesized thinking block with provenance signature |
| `redacted_thinking` | Pérdida | — | no upstream counterpart |
| `tool_use` | Exacta | tool_calls[] | arguments parsed; invalid JSON is a hard error |
| `server_tool_use` | Aproximada | annotations / text | url_citation annotations only |
| `web_search_tool_result` | Aproximada | annotations | url + title; encrypted content missing |
| `web_fetch_tool_result` | Pérdida | — | no upstream counterpart |
| `code_execution_tool_result` | Pérdida | — | no upstream counterpart |
| `stop_reason` | Aproximada | finish_reason | content_filter -> refusal; stop_sequence unrecoverable |
| `stop_sequence` | Pérdida | — | not reported upstream |
| `usage.input_tokens` | Exacta | prompt_tokens - cached | Anthropic input excludes cache reads |
| `usage.output_tokens` | Exacta | completion_tokens |  |
| `usage.cache_creation_input_tokens` | Pérdida | — | no creation counter upstream |
| `usage.cache_read_input_tokens` | Exacta | prompt_tokens_details.cached_tokens |  |
| `usage.cache_creation` | Pérdida | — | no TTL breakdown |
| `usage.server_tool_use` | Aproximada | counted interceptions | only tools NEXUS executed |
| `usage.service_tier` | Exacta | service_tier | when the upstream reports it |
| `usage.speed` | Pérdida | — | no upstream counterpart |
| `usage.inference_geo` | Pérdida | — | no upstream counterpart |
| `usage.iterations` | Pérdida | — | no upstream counterpart |

#### Response · OpenAI → Anthropic · Responses

| Ítem Anthropic | Fidelidad | Contraparte OpenAI | Nota |
|---|---|---|---|
| `text` | Exacta | message output_text |  |
| `thinking` | Aproximada | reasoning summary/content | signature synthesized; encrypted content not replayable |
| `redacted_thinking` | Aproximada | reasoning.encrypted_content | opaque blob kept verbatim |
| `tool_use` | Exacta | function_call item |  |
| `server_tool_use` | Exacta | web_search_call item | id + action query |
| `web_search_tool_result` | Aproximada | web_search_call + annotations | encrypted payload missing |
| `web_fetch_tool_result` | Pérdida | — | no web_fetch output item |
| `code_execution_tool_result` | Aproximada | code_interpreter_call | output text approximated |
| `stop_reason` | Exacta | status + incomplete_details | max_output_tokens -> max_tokens; content_filter -> refusal |
| `stop_sequence` | Pérdida | — | not reported upstream |
| `usage.input_tokens` | Exacta | input_tokens - cached |  |
| `usage.output_tokens` | Exacta | output_tokens |  |
| `usage.cache_creation_input_tokens` | Pérdida | — | no creation counter upstream |
| `usage.cache_read_input_tokens` | Exacta | input_tokens_details.cached_tokens |  |
| `usage.cache_creation` | Pérdida | — | no TTL breakdown |
| `usage.server_tool_use` | Aproximada | web_search_call count |  |
| `usage.service_tier` | Exacta | service_tier |  |
| `usage.speed` | Pérdida | — | no upstream counterpart |
| `usage.inference_geo` | Pérdida | — | no upstream counterpart |
| `usage.iterations` | Pérdida | — | no upstream counterpart |

#### Stream · OpenAI SSE → Anthropic SSE · Chat Completions

| Ítem Anthropic | Fidelidad | Contraparte OpenAI | Nota |
|---|---|---|---|
| `message_start` | Exacta | first chunk | id/model/usage synthesized |
| `content_block_start` | Exacta | delta text/tool_calls start |  |
| `content_block_delta` | Exacta | delta content/tool_calls |  |
| `content_block_stop` | Exacta | block transition / finish |  |
| `message_delta` | Exacta | finish_reason chunk | stop_reason + usage |
| `message_stop` | Exacta | [DONE] | also emitted by the EOF finalizer |
| `ping` | Aproximada | anthropic.keep-alive | NEXUS keep-alive, not upstream |
| `error` | Exacta | stream error event |  |
| `text_delta` | Exacta | delta.content |  |
| `input_json_delta` | Exacta | delta.tool_calls[].function.arguments | fragments forwarded verbatim |
| `thinking_delta` | Exacta | delta.reasoning_content | normalized by the ReasoningTransducer |
| `signature_delta` | Aproximada | synthesized | NEXUS provenance, never a real Anthropic MAC |
| `citations_delta` | Pérdida | — | Chat stream carries no citations |

#### Stream · OpenAI SSE → Anthropic SSE · Responses

| Ítem Anthropic | Fidelidad | Contraparte OpenAI | Nota |
|---|---|---|---|
| `message_start` | Exacta | response.created |  |
| `content_block_start` | Exacta | response.output_item.added |  |
| `content_block_delta` | Exacta | *.delta events |  |
| `content_block_stop` | Exacta | response.output_item.done |  |
| `message_delta` | Exacta | response.completed / incomplete | stop_reason + usage |
| `message_stop` | Exacta | response.completed |  |
| `ping` | Aproximada | response.in_progress | no Anthropic ping needed |
| `error` | Exacta | response.failed / error |  |
| `text_delta` | Exacta | response.output_text.delta |  |
| `input_json_delta` | Exacta | response.function_call_arguments.delta |  |
| `thinking_delta` | Exacta | response.reasoning_*_text.delta |  |
| `signature_delta` | Aproximada | synthesized | NEXUS provenance |
| `citations_delta` | Aproximada | response.output_text.annotation.added | annotation -> citation note |


## 7. Pérdidas actuales de NIG y prioridad

Prioridad por impacto en trabajo real de Claude Code.

| # | Pérdida | Efecto en CC | Prioridad | Estado en este frente |
|---|---|---|---|---|
| 1 | Imágenes dentro de `tool_result` aplanadas a texto | `Read` de una imagen/PDF devuelve solo texto; el modelo no ve el contenido | **P0** | Prototipo `chat::split_tool_result_content` (+ test); en Responses es exacta |
| 2 | Bloques `document` descartados (IR no los modela) | PDFs y documentos de contexto desaparecen | **P0** | Prototipo `chat::lower_unknown_block`; en Responses `input_file` |
| 3 | `tool_choice` ignorado (se enviaba siempre `None`) | Se pierde la selección forzada de herramienta (`any`, `tool`) | **P0** | **Corregido** (Chat) |
| 4 | `finish_reason=content_filter` → `end_turn` | CC trata un turno filtrado como completado | **P0** | **Corregido** (`refusal`) |
| 5 | `content` en array rompe el parseo de la respuesta | Una respuesta válida del upstream falla entera (502) | **P0** | **Corregido** (`ChatContent`) |
| 6 | `content` en array en el stream descarta el chunk | Texto desaparece en silencio | **P0** | **Corregido** (`ChatContent`) |
| 7 | `n>1` choices descartadas | Se pierde la respuesta alternativa | P1 | Pérdida explícita (métrica) |
| 8 | `refusal` del mensaje ignorado | Texto de rechazo perdido | P1 | **Corregido** vía partes |
| 9 | Anotaciones `url_citation` ignoradas | Citas sin enlace | P1 | Pérdida explícita |
| 10 | `is_error` de `tool_result` sin campo destino | El modelo no sabe que la herramienta falló | P1 | Documentado (ambos dialectos) |
| 11 | `cache_control` descartado | Sin pistas de caché; coste | P1 | Documentado (los proveedores cachean automáticamente) |
| 12 | Firma de `thinking` no reenviable | El razonamiento previo se degrada a texto | P1 | Por diseño: se emite procedencia `nexus:v1:` |
| 13 | `redacted_thinking` descartado | Estado de razonamiento opaco perdido | P1 | Documentado |
| 14 | Resultados de server tools descartados | Historial de `web_search`/`web_fetch` perdido | P1 | Prototipo: nota de texto + pérdidas explícitas |
| 15 | `metadata` descartado | Identificadores de cliente | P2 | Documentado |
| 16 | `stop_sequence` irrecuperable | CC no distingue por qué paró | P2 | Documentado |
| 17 | `audio` ignorado | Contenido de audio perdido | P2 | Pérdida explícita |
| 18 | `service_tier` ignorado en usage | Campo de usage ausente | P2 | **Corregido** (Chat) |
| 19 | `cache_creation_input_tokens` no existe upstream | Se informa 0 | P2 | Documentado |
| 20 | `function_call` legacy en stream | Llamada de herramienta perdida | P2 | Pérdida explícita |

Gaps de otros frentes (documentados, no tocados aquí): `ImageSource` exige `media_type`+`data`,
así que una imagen Anthropic con `source.type=url|file` hace fallar el parseo del request; y el
bloque `text` pierde `citations` al deserializar (`KnownContentBlock::Text`). Ambos pertenecen
al passthrough Anthropic (frente A).

## 8. Lo implementado

### 8.1 Chat Completions (cableado al proxy)

- `adapters::chat::tool_choice_to_chat`: `auto|any|none|tool` → forma OpenAI y
  `parallel_tool_calls=false` cuando el cliente desactiva el paralelismo. Se aplica en
  `transform::anthropic_to_openai` para dialectos OpenAI (el dialecto Anthropic lo recibe
  verbatim).
- `adapters::chat::stop_reason`: única fuente para batch y stream. Prioridad
  `length` > `refusal` > `tool_use` > `end_turn` (COR-19 se mantiene: un turno truncado
  gana a la tool call).
- `adapters::chat::ChatContent`: parsea `content` como string o array de partes y recoge
  texto, anotaciones, `refusal` y `audio`.
- `openai_to_anthropic_with_losses`: devuelve la respuesta Anthropic más las pérdidas
  (choices extra, citas, audio, partes desconocidas). `handle_non_streaming` las registra.
- `usage.service_tier` se propaga desde la respuesta Chat.
- `function_call` legacy de la respuesta se mapea a `tool_use`.
- El stream registra pérdidas de `delta.function_call`, choices extra, citas y audio.
- `IrLoss` del lowering de request se registra como métrica además del log.

### 8.2 Prototipos Chat (puros, testeados, sin cablear)

Se dejan sin cablear a propósito porque necesitan una decisión de capacidad por modelo
(vision / aceptación de `file` parts) que pertenece a configuración de proveedor:

- `chat::split_tool_result_content`: separa el texto de la herramienta de las imágenes, que
  irían a un mensaje de usuario posterior (los mensajes `tool` son texto-only).
- `chat::lower_unknown_block`: `document` → parte `file` o texto; resultados de server
  tools → nota legible; `redacted_thinking` → pérdida explícita.

### 8.3 Responses API (prototipo completo)

`src/adapters/responses.rs`:

- `request_from_ir`: request Anthropic (vía IR) → body Responses. `system` → `instructions`;
  bloques de mensaje → ítems `message`; `tool_use` → `function_call`; `tool_result` →
  `function_call_output` (texto **e imágenes**); `document` → `input_file`; tools planas +
  `web_search` builtin; `tool_choice`, `parallel_tool_calls`, `reasoning`, `text.format`,
  `metadata`, `max_output_tokens`.
- `response_to_anthropic`: ítems de salida → bloques Anthropic, incluido `web_search_call`
  como par `server_tool_use` + `web_search_tool_result`, `reasoning` como `thinking` (o
  `redacted_thinking` si solo hay `encrypted_content`), usage con caché separada y
  `stop_reason` desde `status`/`incomplete_details`.
- `ResponsesStreamTranslator`: máquina de estados SSE Responses → SSE Anthropic con
  `message_start`, bloques ordenados, `signature_delta` de procedencia, `message_delta` con
  usage y `message_stop`; finalizador idempotente para EOF sin evento terminal.
- No está cableado al proxy: requiere `UpstreamType::OpenAIResponses` y la URL
  `/v1/responses` (frente de proveedores).

### 8.4 Fixtures dorados y tests

| Fixture | Consumidor | Test |
|---|---|---|
| `chat_request.anthropic.json` + `.openai.golden.json` | `transform::anthropic_to_openai` | `chat_request_fixture_matches_the_golden_openai_request` |
| `chat_response.openai.json` + `.anthropic.golden.json` | `openai_to_anthropic_with_losses` | `chat_response_fixture_matches_the_golden_anthropic_response` |
| `chat_stream.openai.sse` + `.anthropic.golden.sse` | `proxy::streaming::create_sse_stream` | `chat_stream_fixture_matches_the_golden_anthropic_sse` |
| `responses_request.anthropic.json` + `.openai.golden.json` | `responses::request_from_ir` | `request_fixture_matches_the_golden_body` |
| `responses_response.openai.json` + `.anthropic.golden.json` | `responses::response_to_anthropic` | `response_fixture_matches_the_golden_anthropic_response` |
| `responses_stream.openai.sse` + `.anthropic.golden.sse` | `ResponsesStreamTranslator` | `stream_fixture_matches_the_golden_anthropic_sse` |

La firma de procedencia (`nexus:v1:` + HMAC con secreto por proceso) se normaliza a
`<provenance>` en la comparación del fixture de respuesta Chat: es no determinista por
diseño. En los goldens de Responses se usa `SignatureMode::Omit` y un test aparte verifica
que el modo por defecto emite `signature_delta`.

## 9. Plan de integración de Responses

1. `UpstreamType::OpenAIResponses` en `config.rs` (`UPSTREAM_<NAME>_TYPE=openai_responses`)
   y URL `{base}/v1/responses`.
2. En el handler, para ese dialecto elegir `adapters::responses::request_from_ir` en vez de
   `transform::anthropic_to_openai`.
3. En batch, `response_to_anthropic`; en stream, `ResponsesStreamTranslator` dentro del
   bucle SSE (el parser `SseParser` ya preserva el nombre del evento).
4. Errores: `response.failed` y `error` deben convertirse en `ProxyError::Upstream` antes de
   emitir el primer evento, o en evento `error` Anthropic después.
5. Usage/calibración: `usage_from_responses` ya produce el split Anthropic; reutilizar
   `observe_upstream_usage` en batch.
6. Retry: los 429/5xx siguen siendo HTTP; un `response.failed` con `error.code=rate_limit`
   dentro de un 200 necesita clasificación propia.

## 10. Riesgos y mitigaciones

| Riesgo | Mitigación |
|---|---|
| Imágenes en `tool_result` rompen modelos text-only si se cablean | Prototipo puro + flag de capacidad pendiente; hoy se mantiene el comportamiento conservador |
| Partes `file` rechazadas por NIM | No cableadas; solo en el prototipo |
| Anotaciones fabricadas como server tools confunden a CC | Se emiten solo en Responses desde `web_search_call` real; en Chat se reportan como pérdida |
| Firma sintética no verificable por Anthropic | Prefijo `nexus:v1:` reconocible; nunca se presenta como firma real; `strip_retry` de CC la absorbe |
| `encrypted_content` no reenviable a Anthropic | Se conserva en `redacted_thinking` y se reporta la pérdida de replay |
| Respuestas Responses con `status=failed` | `stop_reason=None` + plan de error explícito en la integración |
| Emisiones de eventos Anthropic fuera de orden | El traductor cierra el bloque abierto antes de abrir otro; un test golden fija el orden |
| Tests de env/globales interfiriendo | No se mutan variables de entorno; la firma se parametriza por `SignatureMode` |

## 11. Gate

`task check` = `cargo fmt --check` + `cargo clippy -- -D warnings` + `cargo test`.

Resultado en este frente: ver la sección de verificación al final del reporte (652 tests de unidad + 19 de integración/cli/versión, 0 fallos).
