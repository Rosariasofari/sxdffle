#ifndef SXDFFLE_IOS_H
#define SXDFFLE_IOS_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

void *sxd_embed_start(const char *config_json, void *layer, uint32_t width, uint32_t height);
void sxd_embed_stop(void *handle);
void sxd_embed_resize(void *handle, uint32_t width, uint32_t height);
void sxd_embed_touch(void *handle, uint32_t phase, float x, float y);
void sxd_embed_scroll(void *handle, float dy);
void sxd_embed_key(void *handle, uint32_t down, const char *tag);
void sxd_embed_set_zoom(void *handle, float zoom);
void sxd_embed_set_stage_size(void *handle, uint32_t width, uint32_t height);
void sxd_embed_set_render_paused(void *handle, uint32_t paused);
void sxd_embed_trim_memory(void *handle);
int32_t sxd_embed_status(void *handle);
int32_t sxd_embed_memory(uint32_t *rss_mb, uint32_t *avail_mb);
uint64_t sxd_embed_frame_count(void *handle);
char *sxd_embed_external_call(void *handle, const char *name, const char *args_json);
void sxd_free_string(void *ptr);
const char *sxd_build_tag(void);

#ifdef __cplusplus
}
#endif

#endif
