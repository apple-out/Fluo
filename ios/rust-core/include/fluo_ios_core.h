#ifndef FLUO_IOS_CORE_H
#define FLUO_IOS_CORE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Loads an on-device GGUF model (e.g., Hy-MT2-1.8B) into memory with Metal GPU offload.
/// Returns 0 on success, non-zero on failure.
int32_t fluo_load_model(const char *model_path, int32_t n_gpu_layers, uint32_t n_ctx);

/// Returns last model load error string (must be freed with fluo_free_string()).
char *fluo_last_error(void);

/// Translates a single text segment into target_lang ("Korean", "English", "Japanese", "Chinese").
/// Returns a newly allocated UTF-8 JSON string: {"ok":true,"translation":"..."} or {"ok":false,"error":"..."}.
/// Caller MUST free the returned pointer with fluo_free_string().
char *fluo_translate_text(const char *text, const char *target_lang, const char *style);

/// Same as fluo_translate_text, with optional glossary rules text (one per line, e.g. "Source -> Target").
/// Caller MUST free the returned pointer with fluo_free_string().
char *fluo_translate_with_glossary(
    const char *text,
    const char *target_lang,
    const char *style,
    const char *glossary_hint
);

/// Immediately signals any running on-device token generation loop to abort.
void fluo_cancel_translation(void);

/// Unloads the active GGUF model immediately to free iOS RAM/Metal buffers (call on backgrounding).
void fluo_unload_model(void);

/// Frees a string pointer returned by fluo_* functions.
void fluo_free_string(char *ptr);

/// Prepares a family-aware translation request (prompts, sampling options, dynamic max_tokens, cache_key, shortcuts)
/// for Swift runtimes such as LiteRT-LM (Gemma 4 E2B), Core ML ANE, or llama.cpp.
/// Input: UTF-8 JSON object. Returns newly allocated UTF-8 JSON string (must be freed with fluo_free_string()).
char *fluo_prepare_translation_request(const char *request_json);

/// Post-processes raw model output: strips thinking/thought/meta/code fences, verifies inline markers,
/// checks Japanese/CJK residue ratio (excluding DNT terms) and Hy-MT3 line-count integrity.
/// Input: UTF-8 JSON object. Returns newly allocated UTF-8 JSON string (must be freed with fluo_free_string()).
char *fluo_postprocess_translation(const char *request_json);

/// Packs short consecutive paragraphs into <p0>...</p0>\n<p1>...</p1>... batches (max 4 items, ~200 chars).
/// Input: UTF-8 JSON array of { "key": "...", "text": "...", "kind": "paragraph" }.
/// Returns newly allocated UTF-8 JSON string (must be freed with fluo_free_string()).
char *fluo_pack_short_paragraph_batch(const char *segments_json);

/// Unpacks a <p0>...</p0> batch response and strictly verifies tag count, order, non-empty bodies, and markers.
/// Input: UTF-8 JSON { "sources": ["..."], "raw_output": "...", "target_lang": "Korean", "model_id": "...", "glossary_hint": "..." }.
/// Returns newly allocated UTF-8 JSON string (must be freed with fluo_free_string()).
char *fluo_unpack_short_paragraph_batch(const char *batch_output_json);

#ifdef __cplusplus
}
#endif

#endif /* FLUO_IOS_CORE_H */
