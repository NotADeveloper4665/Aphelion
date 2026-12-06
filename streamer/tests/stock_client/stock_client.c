/* Hosted acceptance client using the pinned stock Moonlight common C library.
 * No UI, input, or desktop access: capture startup and recovery IDRs from loopback. */
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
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
static atomic_uint sustained_units, tone_windows;
static int trace_arrival;
static unsigned trace_count;
static struct { unsigned frame; unsigned long long arrival; } arrivals[600];
static unsigned soak_seconds;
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
    if (trace_arrival && trace_count < sizeof(arrivals) / sizeof(arrivals[0])) {
        struct timespec stamp;
        if (clock_gettime(CLOCK_MONOTONIC, &stamp) == 0) {
            arrivals[trace_count].frame = (unsigned)unit->frameNumber;
            arrivals[trace_count].arrival = (unsigned long long)stamp.tv_sec * 1000000 + stamp.tv_nsec / 1000;
            ++trace_count;
        }
    }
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
    if (!require_tone || (!soak_seconds && atomic_load(&got_tone))) return;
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
            if (tone_cycles >= 80 && tone_cycles <= 96) {
                atomic_store(&got_tone, true);
                atomic_fetch_add(&tone_windows, 1);
            }
            tone_samples = tone_cycles = 0;
        }
    }
}

static double monotonic_seconds(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(2);
    }
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1000000000.0;
}

static int run_soak(const struct timespec *poll_interval) {
    const double startup = monotonic_seconds() + 14.0;
    while ((!atomic_load(&got_tone) || atomic_load(&sustained_units) < 120) &&
           monotonic_seconds() < startup) nanosleep(poll_interval, NULL);
    if (!atomic_load(&got_tone) || atomic_load(&sustained_units) < 120) {
        fputs("Soak could not establish both audio and video\n", stderr);
        return 0;
    }
    unsigned frames = atomic_load(&sustained_units), tones = atomic_load(&tone_windows);
    unsigned previous_frames = frames, previous_tones = tones;
    const double start = monotonic_seconds();
    double last_frame = start, last_tone = start, last_report = start;
    while (monotonic_seconds() - start < soak_seconds) {
        nanosleep(poll_interval, NULL);
        const double now = monotonic_seconds();
        const unsigned current_frames = atomic_load(&sustained_units);
        const unsigned current_tones = atomic_load(&tone_windows);
        if (current_frames != previous_frames) last_frame = now;
        if (current_tones != previous_tones) last_tone = now;
        if (now - last_frame > 2.0 || now - last_tone > 3.0) {
            fprintf(stderr, "Soak stalled at %.1fs: video gap %.2fs, tone gap %.2fs\n",
                    now - start, now - last_frame, now - last_tone);
            return 0;
        }
        previous_frames = current_frames;
        previous_tones = current_tones;
        if (now - last_report >= 30.0 || now - start >= soak_seconds) {
            const double fps = (current_frames - frames) / (now - last_report);
            fprintf(stderr, "Soak %.1fs: %.1f video units/s, %u decoded tone windows\n",
                    now - start, fps, current_tones - tones);
            if (now - last_report >= 2.0 && fps < 54.0) return 0;
            frames = current_frames;
            tones = current_tones;
            last_report = now;
        }
    }
    fprintf(stderr, "Stock Moonlight delivered continuous GPU H.264 and decoded audio for %u seconds.\n", soak_seconds);
    return 1;
}

int main(int argc, char **argv) {
    if (argc == 6 && strcmp(argv[4], "--720p-remote-audio") == 0) {
        char *end;
        errno = 0;
        const unsigned long seconds = strtoul(argv[5], &end, 10);
        if (errno || end == argv[5] || *end || seconds < 10 || seconds > 3600) return 2;
        soak_seconds = (unsigned)seconds;
    }
    require_tone = (argc == 5 || soak_seconds) && strcmp(argv[4], "--720p-remote-audio") == 0;
    sustained_remote = require_tone || (argc == 5 && strcmp(argv[4], "--720p-remote") == 0);
    const int video_only = (sustained_remote && !require_tone) || (argc == 5 && strcmp(argv[4], "--video-only") == 0);
    if (argc != 4 && !video_only && !require_tone) return 2; // authenticated loopback RTSP URL and two output files
    const char *trace_setting = getenv("APHELION_FRAME_TIMING");
    trace_arrival = trace_setting && strcmp(trace_setting, "1") == 0;
    alarm(soak_seconds ? soak_seconds + 45 : 25);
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
    int soak_passed = 1;
    if (soak_seconds) {
        soak_passed = run_soak(&sleep_interval);
    } else if (sustained_remote) {
        for (int index = 0; index < 800 && (atomic_load(&sustained_units) < 480 ||
                 (require_tone && !atomic_load(&got_tone))); ++index)
            nanosleep(&sleep_interval, NULL);
    } else {
        for (int index = 0; index < 500 && (!atomic_load(&got_idr) || !atomic_load(&got_recovery) || (!video_only && !atomic_load(&got_audio))); ++index)
            nanosleep(&sleep_interval, NULL);
    }
    LiStopConnection();
    for (unsigned i = 0; i < trace_count; ++i)
        fprintf(stderr, "APHELION_CLIENT_TIMING %u %llu\n", arrivals[i].frame, arrivals[i].arrival);
    if (tone_decoder) opus_decoder_destroy(tone_decoder);
    fclose(video);
    fclose(recovery);
    if (!soak_passed) return 6;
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
