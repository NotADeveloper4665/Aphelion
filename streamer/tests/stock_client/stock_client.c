/* Hosted acceptance client using the pinned stock Moonlight common C library.
 * No UI, input, or desktop access: capture one real decode unit from loopback. */
#define _POSIX_C_SOURCE 200809L
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include "Limelight.h"

static FILE *video;
static atomic_bool got_idr, got_audio;

static void log_message(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    vfprintf(stderr, fmt, args);
    va_end(args);
}
static void failed(int stage, int error) {
    fprintf(stderr, "Stock Moonlight stage %s failed: %d\n", LiGetStageName(stage), error);
}
static int submit_video(PDECODE_UNIT unit) {
    if (unit->frameType != FRAME_TYPE_IDR || atomic_load(&got_idr)) return DR_OK;
    if (unit->fullLength <= 0 || !unit->bufferList) return DR_NEED_IDR;
    for (PLENTRY piece = unit->bufferList; piece; piece = piece->next) {
        if (piece->length <= 0 || fwrite(piece->data, 1, (size_t)piece->length, video) != (size_t)piece->length)
            return DR_NEED_IDR;
    }
    if (fflush(video) == 0) atomic_store(&got_idr, true);
    return DR_OK;
}
static void submit_audio(char *data, int length) {
    if (data && length > 0) atomic_store(&got_audio, true);
}

int main(int argc, char **argv) {
    if (argc != 3) return 2; // authenticated loopback RTSP URL, output file
    alarm(25);
    video = fopen(argv[2], "wb");
    if (!video) return 2;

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
    config.width = 640;
    config.height = 360;
    config.fps = 60;
    config.bitrate = 3000;
    config.packetSize = 1024;
    config.streamingRemotely = STREAM_CFG_LOCAL;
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
    const int start = LiStartConnection(&server, &config, &listener, &decoder, &audio, NULL, 0, NULL, 0);
    if (start != 0) {
        fclose(video);
        return 3;
    }
    const struct timespec sleep_interval = {0, 20 * 1000 * 1000};
    for (int index = 0; index < 500 && (!atomic_load(&got_idr) || !atomic_load(&got_audio)); ++index)
        nanosleep(&sleep_interval, NULL);
    LiStopConnection();
    fclose(video);
    if (!atomic_load(&got_idr) || !atomic_load(&got_audio)) {
        fprintf(stderr, "Stock client received video IDR=%d audio=%d\n", atomic_load(&got_idr), atomic_load(&got_audio));
        return 4;
    }
    puts("Stock Moonlight received an H.264 IDR decode unit and an Opus audio packet");
    return 0;
}
