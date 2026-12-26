/* Puente mínimo a libvpx (VP8), compilado contra las cabeceras del sistema: así Rust no depende
 * de la disposición de las estructuras de libvpx (cambia entre versiones). */
#include <stdlib.h>
#include <string.h>
#include <vpx/vpx_encoder.h>
#include <vpx/vpx_decoder.h>
#include <vpx/vp8cx.h>
#include <vpx/vp8dx.h>

typedef void (*cl_sink)(void *user, const unsigned char *data, size_t len, int key);

typedef struct {
    vpx_codec_ctx_t ctx;
    vpx_image_t img;
    int w, h;
} cl_enc;

/* Tiempo real, tasa constante, sin frames de retraso y resistente a pérdidas. */
cl_enc *cl_vp8_enc_new(int w, int h, int fps, int kbps, int threads, int screen) {
    vpx_codec_enc_cfg_t cfg;
    if (vpx_codec_enc_config_default(vpx_codec_vp8_cx(), &cfg, 0))
        return NULL;
    cfg.g_w = w;
    cfg.g_h = h;
    cfg.g_timebase.num = 1;
    cfg.g_timebase.den = fps;
    cfg.g_threads = threads;
    cfg.g_lag_in_frames = 0;
    cfg.g_error_resilient = VPX_ERROR_RESILIENT_DEFAULT;
    cfg.rc_end_usage = VPX_CBR;
    cfg.rc_target_bitrate = kbps;
    cfg.rc_min_quantizer = 4;
    cfg.rc_max_quantizer = 56;
    cfg.rc_undershoot_pct = 100;
    cfg.rc_overshoot_pct = 15;
    cfg.rc_buf_initial_sz = 500;
    cfg.rc_buf_optimal_sz = 600;
    cfg.rc_buf_sz = 1000;
    cfg.rc_dropframe_thresh = 25;
    cfg.kf_mode = VPX_KF_AUTO;
    cfg.kf_max_dist = fps * 3;
    cl_enc *e = calloc(1, sizeof *e);
    if (!e)
        return NULL;
    if (vpx_codec_enc_init(&e->ctx, vpx_codec_vp8_cx(), &cfg, 0)) {
        free(e);
        return NULL;
    }
    vpx_codec_control(&e->ctx, VP8E_SET_CPUUSED, 12); /* lo más rápido razonable */
    vpx_codec_control(&e->ctx, VP8E_SET_NOISE_SENSITIVITY, 0);
    vpx_codec_control(&e->ctx, VP8E_SET_STATIC_THRESHOLD, 1);
    vpx_codec_control(&e->ctx, VP8E_SET_MAX_INTRA_BITRATE_PCT, 300);
    if (screen) /* texto nítido; pocos cambios entre cuadros */
        vpx_codec_control(&e->ctx, VP8E_SET_SCREEN_CONTENT_MODE, 1);
    e->w = w;
    e->h = h;
    return e;
}

int cl_vp8_encode(cl_enc *e, unsigned char *i420, long long pts, int force_kf, cl_sink sink, void *user) {
    if (!vpx_img_wrap(&e->img, VPX_IMG_FMT_I420, e->w, e->h, 1, i420))
        return -1;
    if (vpx_codec_encode(&e->ctx, &e->img, pts, 1, force_kf ? VPX_EFLAG_FORCE_KF : 0, VPX_DL_REALTIME))
        return -1;
    vpx_codec_iter_t it = NULL;
    const vpx_codec_cx_pkt_t *p;
    while ((p = vpx_codec_get_cx_data(&e->ctx, &it)))
        if (p->kind == VPX_CODEC_CX_FRAME_PKT)
            sink(user, p->data.frame.buf, p->data.frame.sz, (p->data.frame.flags & VPX_FRAME_IS_KEY) != 0);
    return 0;
}

void cl_vp8_enc_free(cl_enc *e) {
    if (e) {
        vpx_codec_destroy(&e->ctx);
        free(e);
    }
}

typedef struct {
    vpx_codec_ctx_t ctx;
} cl_dec;

cl_dec *cl_vp8_dec_new(void) {
    cl_dec *d = calloc(1, sizeof *d);
    vpx_codec_dec_cfg_t cfg = {1, 0, 0};
    if (!d)
        return NULL;
    if (vpx_codec_dec_init(&d->ctx, vpx_codec_vp8_dx(), &cfg, 0)) {
        free(d);
        return NULL;
    }
    return d;
}

/* Decodifica y deja el último cuadro en out como I420 compacto. 1 = hay cuadro, 0 = no,
 * -1 = error (pedir clave), -2 = out pequeño (w y h dicen el tamaño). */
int cl_vp8_decode(cl_dec *d, const unsigned char *data, size_t len, unsigned char *out, size_t cap, int *w, int *h) {
    if (vpx_codec_decode(&d->ctx, data, (unsigned int)len, NULL, 0))
        return -1;
    vpx_codec_iter_t it = NULL;
    vpx_image_t *img, *last = NULL;
    while ((img = vpx_codec_get_frame(&d->ctx, &it)))
        last = img;
    if (!last)
        return 0;
    int W = (int)last->d_w, H = (int)last->d_h, cw = (W + 1) / 2, ch = (H + 1) / 2;
    *w = W;
    *h = H;
    if ((size_t)W * H + 2 * (size_t)cw * ch > cap)
        return -2;
    unsigned char *o = out;
    for (int y = 0; y < H; y++, o += W)
        memcpy(o, last->planes[0] + (size_t)y * last->stride[0], W);
    for (int p = 1; p <= 2; p++)
        for (int y = 0; y < ch; y++, o += cw)
            memcpy(o, last->planes[p] + (size_t)y * last->stride[p], cw);
    return 1;
}

void cl_vp8_dec_free(cl_dec *d) {
    if (d) {
        vpx_codec_destroy(&d->ctx);
        free(d);
    }
}
