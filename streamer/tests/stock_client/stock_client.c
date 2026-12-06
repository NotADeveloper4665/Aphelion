/* Hosted acceptance client using the pinned stock Moonlight common C library.
 * No UI, input, or desktop access: capture startup and recovery IDRs from loopback. */
#define _POSIX_C_SOURCE 200809L
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <opus.h>
#include "Limelight.h"

static FILE *video, *recovery;
static atomic_bool got_idr, requested_refresh, got_recovery, got_audio;
static atomic_uint sustained_units;
static int sustained_remote;
static int require_tone;
static OpusDecoder *tone_decoder;
static atomic_bool got_tone;
static int tone_samples, tone_cycles, tone_positive;

static void log_message(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    vfprintf(stderr, fmt, args);
    va_end(args);
}
static void failed(int stage, int error) {
    fprintf(stderr, "Stock Moonlight stage %s failed: %d\n", LiGetStageName(stage), error);
}
static int write_idr(FILE *out, PDECODE_UNIT unit) {
    if (unit->fullLength <= 0 || !unit->bufferList) return 0;
    for (PLENTRY piece = unit->bufferList; piece; piece = piece->next) {
        if (piece->length <= 0 || fwrite(piece->data, 1, (size_t)piece->length, out) != (size_t)piece->length)
            return 0;
    }
    return fflush(out) == 0;
}

static int submit_video(PDECODE_UNIT unit) {
    if (!atomic_load(&got_idr)) {
        if (unit->frameType != FRAME_TYPE_IDR) return DR_OK;
        if (!write_idr(video, unit)) return DR_NEED_IDR;
        atomic_store(&got_idr, 1);
    } else if (sustained_remote) {
        if (unit->fullLength > 0 && unit->bufferList) atomic_fetch_add(&sustained_units, 1);
    } else if (unit->frameType != FRAME_TYPE_IDR && !atomic_exchange(&requested_refresh, 1)) {
        // Simulate a decoder losing its reference frame; let stock Moonlight
        // send its own urgent authenticated recovery request.
        return DR_NEED_IDR;
    } else if (unit->frameType == FRAME_TYPE_IDR && atomic_load(&requested_refresh)
               && !atomic_load(&got_recovery) && unit->frameNumber < 32) {
        // This is far earlier than the software encoder's ordinary GOP.
        if (!write_idr(recovery, unit)) return DR_NEED_IDR;
        atomic_store(&got_recovery, 1);
    }
    return DR_OK;
}
static void submit_audio(char *data, int length) {
    if (!data || length <= 0) return;
    atomic_store(&got_audio, true);
    if (!require_tone || atomic_load(&got_tone)) return;
    opus_int16 pcm[2 * 5760];
    const int samples = opus_decode(tone_decoder, (const unsigned char *)data, length, pcm, 5760, 0);
    for (int i = 0; i < samples; ++i) {
        const opus_int16 value = pcm[2 * i];
        if (tone_samples == 0 && value >= -64 && value <= 64) continue;
        ++tone_samples;
        if (value > 64 && !tone_positive) { tone_positive = 1; ++tone_cycles; }
        else if (value < -64) { tone_positive = 0; }
        if (tone_samples == 9600) {
            // 0.2 s of the fixture's 440 Hz tone should contain about 88 rising edges.
            if (tone_cycles >= 80 && tone_cycles <= 96) atomic_store(&got_tone, true);
            tone_samples = tone_cycles = 0;
        }
    }
}

int main(int argc, char **argv) {
    require_tone = argc == 5 && strcmp(argv[4], "--720p-remote-audio") == 0;
    sustained_remote = require_tone || (argc == 5 && strcmp(argv[4], "--720p-remote") == 0);
    const int video_only = (sustained_remote && !require_tone) || (argc == 5 && strcmp(argv[4], "--video-only") == 0);
    if (argc != 4 && !video_only && !require_tone) return 2; // authenticated loopback RTSP URL and two output files
    alarm(25);
    video = fopen(argv[2], "wb");
    if (!video) return 2;
    recovery = fopen(argv[3], "wb");
    if (!recovery) { fclose(video); return 2; }

    SERVER_INFORMATION server;
    STREAM_CONFIGURATION config;
    CONNECTION_LISTENER_CALLBACKS listener;
    DECODER_RENDERER_CALLBACKS decoder;
    AUDIO_RENDERER_CALLBACKS audio;
    LiInitializeServerInformation(&server);
    LiInitializeStreamConfiguration(&config);
    LiInitializeConnectionCallbacks(&listener);
    LiInitializeVideoCallbacks(&decoder);
    LiInitializeAudioCallbacks(&audio);

    server.address = "127.0.0.1";
    server.serverInfoAppVersion = "7.1.431.-1";
    server.serverInfoGfeVersion = "3.23.0.74";
    server.rtspSessionUrl = argv[1];
    server.serverCodecModeSupport = 1;
    config.width = sustained_remote ? 1280 : 640;
    config.height = sustained_remote ? 720 : 360;
    config.fps = 60;
    config.bitrate = sustained_remote ? 20000 : 3000;
    config.packetSize = 1024;
    config.streamingRemotely = sustained_remote ? STREAM_CFG_REMOTE : STREAM_CFG_LOCAL;
    config.audioConfiguration = AUDIO_CONFIGURATION_STEREO;
    config.supportedVideoFormats = VIDEO_FORMAT_H264;
    memset(config.remoteInputAesKey, 0x31, sizeof(config.remoteInputAesKey));
    /* The Rust fixture passes signed rikeyid -2 (big-endian iv prefix). */
    const unsigned char key_id[4] = {0xff, 0xff, 0xff, 0xfe};
    memcpy(config.remoteInputAesIv, key_id, sizeof(key_id));
    listener.logMessage = log_message;
    listener.stageFailed = failed;
    decoder.capabilities = CAPABILITY_DIRECT_SUBMIT;
    decoder.submitDecodeUnit = submit_video;
    audio.decodeAndPlaySample = submit_audio;
    if (require_tone) {
        int error;
        tone_decoder = opus_decoder_create(48000, 2, &error);
        if (!tone_decoder || error != OPUS_OK) {
            fclose(video);
            fclose(recovery);
            return 3;
        }
    }
    const int start = LiStartConnection(&server, &config, &listener, &decoder, &audio, NULL, 0, NULL, 0);
    if (start != 0) {
        fclose(video);
        fclose(recovery);
        if (tone_decoder) opus_decoder_destroy(tone_decoder);
        return 3;
    }
    const struct timespec sleep_interval = {0, 20 * 1000 * 1000};
    if (sustained_remote) {
        for (int index = 0; index < 800 && (atomic_load(&sustained_units) < 480 ||
                 (require_tone && !atomic_load(&got_tone))); ++index)
            nanosleep(&sleep_interval, NULL);
    } else {
        for (int index = 0; index < 500 && (!atomic_load(&got_idr) || !atomic_load(&got_recovery) || (!video_only && !atomic_load(&got_audio))); ++index)
            nanosleep(&sleep_interval, NULL);
    }
    LiStopConnection();
    if (tone_decoder) opus_decoder_destroy(tone_decoder);
    fclose(video);
    fclose(recovery);
    if (sustained_remote) {
        const unsigned count = atomic_load(&sustained_units);
        fprintf(stderr, "Stock Moonlight delivered %u 720p60 remote-profile units after the initial IDR\n", count);
        if (require_tone) {
            if (!atomic_load(&got_tone)) {
                fprintf(stderr, "Stock client did not decode the private KDE 440 Hz audio tone.\n");
                return 5;
            }
            puts("Stock Moonlight decoded the private KDE 440 Hz audio tone.");
        }
        return atomic_load(&got_idr) && count >= 480 ? 0 : 4;
    }
    if (!atomic_load(&got_idr) || !atomic_load(&got_recovery) || (!video_only && !atomic_load(&got_audio))) {
        fprintf(stderr, "Stock client received startup IDR=%d recovery IDR=%d audio=%d\n", atomic_load(&got_idr), atomic_load(&got_recovery), atomic_load(&got_audio));
        return 4;
    }
    puts(video_only ? "Stock Moonlight received startup and recovery H.264 IDRs"
                    : "Stock Moonlight received startup and recovery H.264 IDRs and an Opus audio packet");
    return 0;
}
