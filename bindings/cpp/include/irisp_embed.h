/*
 * irisp-embed C ABI.
 *
 * Generated-style header (see crates/irisp-embed-ffi/cbindgen.toml to regenerate).
 * Memory rules:
 *   - every `char*` returned by this library must be released with irisp_string_free()
 *   - `event_json` is only valid during the callback invocation; copy it if needed
 *   - agent handles are opaque; calling irisp_agent_free twice is safe
 */
#ifndef IRISP_EMBED_H
#define IRISP_EMBED_H

#include <stdint.h>

#if defined(_WIN32) && defined(IRISP_EMBED_SHARED)
#ifdef IRISP_EMBED_BUILD
#define IRISP_API __declspec(dllexport)
#else
#define IRISP_API __declspec(dllimport)
#endif
#else
#define IRISP_API
#endif

#ifdef __cplusplus
extern "C" {
#endif

typedef void *irisp_agent_t;

/* Receives one event: {"type":"...","run_id":"...","seq":N,"ts_ms":N,"data":{...}} */
typedef void (*irisp_event_cb)(void *user_data, const char *event_json);

/*
 * Host tool implementation.
 * Return 0 on success and set *out_result_json to a JSON value (or a plain string),
 * or return non-zero and set *out_error_json.
 * Both strings MUST be allocated with irisp_string_new() so the library frees
 * them with the same allocator; never pass malloc'd memory.
 */
typedef int32_t (*irisp_tool_fn)(void *user_data, const char *args_json,
                                char **out_result_json, char **out_error_json);

/* Return 1 to allow, 0 to deny (optionally setting *out_reason_json). */
typedef int32_t (*irisp_approval_fn)(void *user_data, const char *request_json,
                                     char **out_reason_json);

/* config_json: {"base_url","model","api_key",...}. Returns NULL on failure. */
IRISP_API irisp_agent_t irisp_agent_new(const char *config_json, char **out_error_json);

IRISP_API int32_t irisp_agent_register_tool(irisp_agent_t agent, const char *spec_json,
                                            irisp_tool_fn fn, void *user_data,
                                            char **out_error_json);

IRISP_API int32_t irisp_agent_set_approval(irisp_agent_t agent, irisp_approval_fn fn,
                                           void *user_data, char **out_error_json);

/*
 * Blocking. Call from a worker thread if the host has an event loop.
 * Both output slots are always written: on failure *out_result_json is NULL,
 * on success *out_error_json is NULL.
 */
IRISP_API int32_t irisp_agent_run(irisp_agent_t agent, const char *prompt,
                                  irisp_event_cb cb, void *user_data,
                                  char **out_result_json, char **out_error_json);

IRISP_API void irisp_agent_cancel(irisp_agent_t agent);
IRISP_API void irisp_agent_reset(irisp_agent_t agent);
/* JSON array. Returns NULL when the handle is invalid (already freed). */
IRISP_API char *irisp_agent_tool_names(irisp_agent_t agent);
/* JSON array. Returns NULL when the handle is invalid (already freed). */
IRISP_API char *irisp_agent_history(irisp_agent_t agent);
IRISP_API void irisp_agent_free(irisp_agent_t agent);

/*
 * Strings handed back to the library (tool results, denial reasons) MUST be
 * allocated with irisp_string_new so that the same allocator frees them.
 * Always release returned strings with irisp_string_free.
 */
IRISP_API char *irisp_string_new(const char *text);
IRISP_API void irisp_string_free(char *text);
IRISP_API char *irisp_version(void);

#ifdef __cplusplus
}
#endif

#endif /* IRISP_EMBED_H */
