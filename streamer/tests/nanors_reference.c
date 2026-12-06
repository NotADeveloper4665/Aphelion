/* Standalone comparison shim; the decoder/encoder are the pinned Moonlight
 * NanoRS submodule, not copied into Aphelion. Input/output are raw byte shards. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include "rs.h"

int main(int argc, char **argv) {
    if (argc != 5) return 2;
    const int data = atoi(argv[2]), parity = atoi(argv[3]), size = atoi(argv[4]);
    if (data < 1 || parity < 1 || data + parity > 255 || size < 1 || size > 2000) return 2;
    const int count = data + parity;
    uint8_t *storage = calloc((size_t) count, (size_t) size);
    if (storage == NULL) return 2;
    uint8_t *shards[255];
    for (int i = 0; i < count; ++i) shards[i] = storage + i * size;
    reed_solomon_init();
    reed_solomon *rs = reed_solomon_new(data, parity);
    if (rs == NULL) { free(storage); return 2; }
    int result = 2;
    if (strcmp(argv[1], "encode") == 0 &&
        fread(storage, size, data, stdin) == (size_t) data &&
        reed_solomon_encode(rs, shards, count, size) == 0 &&
        fwrite(shards[data], size, parity, stdout) == (size_t) parity)
        result = 0;
    if (strcmp(argv[1], "repair-first") == 0 &&
        fread(storage, size, count, stdin) == (size_t) count) {
        uint8_t missing[255] = {1};
        memset(storage, 0, size);
        if (reed_solomon_decode(rs, shards, missing, count, size) == 0 &&
            fwrite(storage, size, 1, stdout) == 1)
            result = 0;
    }
    reed_solomon_release(rs);
    free(storage);
    return result;
}
