// Puente C al procesado de voz de WebRTC (webrtc-audio-processing 2.x): cancelación de eco
// (AEC3), supresión de ruido, filtro de graves y control de ganancia (AGC2). 48 kHz, mono, 10 ms.
#include <cstdint>
#include "api/audio/audio_processing.h"

extern "C" {

void *cl_apm_new(void) {
    webrtc::AudioProcessing::Config c;
    c.pipeline.maximum_internal_processing_rate = 48000;
    c.high_pass_filter.enabled = true;
    c.echo_canceller.enabled = true;
    c.echo_canceller.mobile_mode = false;
    c.noise_suppression.enabled = true;
    c.noise_suppression.level = webrtc::AudioProcessing::Config::NoiseSuppression::kHigh;
    c.gain_controller2.enabled = true;
    c.gain_controller2.adaptive_digital.enabled = true;
    rtc::scoped_refptr<webrtc::AudioProcessing> apm = webrtc::AudioProcessingBuilder().SetConfig(c).Create();
    if (!apm)
        return nullptr;
    return apm.release(); // la referencia la suelta cl_apm_free
}

int cl_apm_render(void *p, int16_t *frame) {
    auto *apm = static_cast<webrtc::AudioProcessing *>(p);
    webrtc::StreamConfig sc(48000, 1);
    return apm->ProcessReverseStream(frame, sc, sc, frame);
}

int cl_apm_capture(void *p, int16_t *frame, int delay_ms) {
    auto *apm = static_cast<webrtc::AudioProcessing *>(p);
    webrtc::StreamConfig sc(48000, 1);
    apm->set_stream_delay_ms(delay_ms);
    return apm->ProcessStream(frame, sc, sc, frame);
}

void cl_apm_free(void *p) {
    if (p)
        static_cast<webrtc::AudioProcessing *>(p)->Release();
}
}
