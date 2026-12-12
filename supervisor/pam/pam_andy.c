// SPDX-License-Identifier: MIT
// In-process, zero-fork, MS_NOSUID-safe PAM authentication module for `andy` Linux containers.
//
// Part of the DE/WM-agnostic `andy` core layer (`supervisor/pam/pam_andy.c`).
//
// Used by `/etc/pam.d/andy-auth` (and any Wayland lockscreen stack such as `swaylock`,
// `hyprlock`, `kscreenlocker`, or `gtklock`) so PAM
// authenticates directly in-process without spawning SUID `unix_chkpwd` or `pam_exec`
// subprocesses (both incompatible with Android `MS_NOSUID` + `PR_SET_NO_NEW_PRIVS` containers).
//
// Hash file resolution order:
//   1. PAM module argument `hash_file=<path>` (explicit admin override in `/etc/pam.d/*`)
//   2. `<pw_dir>/.config/andy/lock.hash` (resolved strictly via `getpwnam_r`)
//   3. `<pw_dir>/.config/omarchy/lock.hash` (profile-compatible fallback via `getpwnam_r`)
// Environment variables (`HOME`, `ANDY_LOCK_HASH_FILE`) are never trusted.
// Format: `sha256$<rounds>$<salt_hex>$<digest_hex>` (100,000-round salted SHA-256, constant-time
// compare). Fails closed (`PAM_AUTH_ERR`) on any `stat`/`fopen` error other than `ENOENT`;
// only accepts the documented initial PIN `"0000"` when every candidate path returns `ENOENT`.

#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <pwd.h>
#include <security/pam_ext.h>
#include <security/pam_modules.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define DEFAULT_LOCK_PIN "0000"
#define MAX_LOCK_ROUNDS 2000000u

static void secure_wipe(void* ptr, size_t len) {
    volatile uint8_t* p = (volatile uint8_t*)ptr;
    while (len--) {
        *p++ = 0;
    }
}

/* --- Self-contained FIPS 180-4 SHA-256 (zero external libcrypto SONAME coupling) --- */

typedef struct {
    uint32_t state[8];
    uint64_t bitlen;
    uint8_t  data[64];
    size_t   datalen;
} Sha256Ctx;

static const uint32_t kSha256K[64] = {
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u,
    0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
    0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
    0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u,
    0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
    0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u,
    0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u,
    0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
    0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u
};

static inline uint32_t rotr32(uint32_t x, uint32_t n) {
    return (x >> n) | (x << (32u - n));
}

static void sha256_transform(Sha256Ctx* ctx, const uint8_t block[64]) {
    uint32_t w[64];
    for (int i = 0; i < 16; ++i) {
        w[i] = ((uint32_t)block[i * 4] << 24) |
               ((uint32_t)block[i * 4 + 1] << 16) |
               ((uint32_t)block[i * 4 + 2] << 8) |
               ((uint32_t)block[i * 4 + 3]);
    }
    for (int i = 16; i < 64; ++i) {
        uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }

    uint32_t a = ctx->state[0], b = ctx->state[1], c = ctx->state[2], d = ctx->state[3];
    uint32_t e = ctx->state[4], f = ctx->state[5], g = ctx->state[6], h = ctx->state[7];
    for (int i = 0; i < 64; ++i) {
        uint32_t S1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + S1 + ch + kSha256K[i] + w[i];
        uint32_t S0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = S0 + maj;

        h = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }
    ctx->state[0] += a; ctx->state[1] += b; ctx->state[2] += c; ctx->state[3] += d;
    ctx->state[4] += e; ctx->state[5] += f; ctx->state[6] += g; ctx->state[7] += h;
    secure_wipe(w, sizeof(w));
}

static void sha256_init(Sha256Ctx* ctx) {
    ctx->datalen = 0;
    ctx->bitlen = 0;
    ctx->state[0] = 0x6a09e667u; ctx->state[1] = 0xbb67ae85u;
    ctx->state[2] = 0x3c6ef372u; ctx->state[3] = 0xa54ff53au;
    ctx->state[4] = 0x510e527fu; ctx->state[5] = 0x9b05688cu;
    ctx->state[6] = 0x1f83d9abu; ctx->state[7] = 0x5be0cd19u;
}

static void sha256_update(Sha256Ctx* ctx, const uint8_t* data, size_t len) {
    for (size_t i = 0; i < len; ++i) {
        ctx->data[ctx->datalen++] = data[i];
        if (ctx->datalen == 64) {
            sha256_transform(ctx, ctx->data);
            ctx->bitlen += 512;
            ctx->datalen = 0;
        }
    }
}

static void sha256_final(Sha256Ctx* ctx, uint8_t out[32]) {
    size_t i = ctx->datalen;
    if (ctx->datalen < 56) {
        ctx->data[i++] = 0x80;
        while (i < 56) ctx->data[i++] = 0x00;
    } else {
        ctx->data[i++] = 0x80;
        while (i < 64) ctx->data[i++] = 0x00;
        sha256_transform(ctx, ctx->data);
        memset(ctx->data, 0, 56);
    }
    ctx->bitlen += (uint64_t)ctx->datalen * 8u;
    for (int j = 0; j < 8; ++j) {
        ctx->data[63 - j] = (uint8_t)(ctx->bitlen >> (j * 8));
    }
    sha256_transform(ctx, ctx->data);
    for (int j = 0; j < 8; ++j) {
        out[j * 4]     = (uint8_t)(ctx->state[j] >> 24);
        out[j * 4 + 1] = (uint8_t)(ctx->state[j] >> 16);
        out[j * 4 + 2] = (uint8_t)(ctx->state[j] >> 8);
        out[j * 4 + 3] = (uint8_t)(ctx->state[j]);
    }
}

static int constant_time_eq(const uint8_t* a, size_t alen, const uint8_t* b, size_t blen) {
    if (alen != blen) return 0;
    uint8_t diff = 0;
    for (size_t i = 0; i < alen; ++i) {
        diff |= (uint8_t)(a[i] ^ b[i]);
    }
    return diff == 0;
}

static int hex_nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static int hex_decode(const char* hex, uint8_t* out, size_t max_out, size_t* out_len) {
    size_t n = strlen(hex);
    if (n == 0 || (n % 2) != 0 || (n / 2) > max_out) return 0;
    for (size_t i = 0; i < n / 2; ++i) {
        int hi = hex_nibble(hex[i * 2]);
        int lo = hex_nibble(hex[i * 2 + 1]);
        if (hi < 0 || lo < 0) return 0;
        out[i] = (uint8_t)((hi << 4) | lo);
    }
    *out_len = n / 2;
    return 1;
}

static void derive_lock_hash(
    const uint8_t* salt, size_t salt_len,
    const uint8_t* secret, size_t secret_len,
    uint32_t rounds,
    uint8_t digest[32]
) {
    Sha256Ctx ctx;
    sha256_init(&ctx);
    static const uint8_t prefix[] = "andy-lock-v1:";
    static const uint8_t colon = ':';
    sha256_update(&ctx, prefix, sizeof(prefix) - 1);
    sha256_update(&ctx, salt, salt_len);
    sha256_update(&ctx, &colon, 1);
    sha256_update(&ctx, secret, secret_len);
    sha256_final(&ctx, digest);

    for (uint32_t r = 1; r < rounds; ++r) {
        sha256_init(&ctx);
        sha256_update(&ctx, digest, 32);
        sha256_update(&ctx, salt, salt_len);
        sha256_final(&ctx, digest);
    }
    secure_wipe(&ctx, sizeof(ctx));
}

static const char* parse_argv_hash_file(int argc, const char** argv) {
    static const char prefix[] = "hash_file=";
    const size_t plen = sizeof(prefix) - 1;
    for (int i = 0; i < argc; ++i) {
        if (argv[i] && strncmp(argv[i], prefix, plen) == 0 && argv[i][plen] != '\0') {
            return argv[i] + plen;
        }
    }
    return NULL;
}

static int resolve_user_home(const char* user, char* out, size_t out_sz) {
    if (!user || user[0] == '\0') {
        return 0;
    }
    struct passwd pwd;
    struct passwd* res = NULL;
    char pwbuf[4096];
    int rc = getpwnam_r(user, &pwd, pwbuf, sizeof(pwbuf), &res);
    if (rc != 0 || !res || !res->pw_dir || res->pw_dir[0] != '/') {
        return 0;
    }
    int n = snprintf(out, out_sz, "%s", res->pw_dir);
    return n > 0 && (size_t)n < out_sz;
}

static int verify_lock_file(FILE* f, const char* candidate) {
    char line[512];
    uint8_t salt[64];
    uint8_t expected[32];
    uint8_t actual[32];
    int ok = 0;

    memset(line, 0, sizeof(line));
    memset(salt, 0, sizeof(salt));
    memset(expected, 0, sizeof(expected));
    memset(actual, 0, sizeof(actual));

    char* got = fgets(line, sizeof(line), f);
    if (!got) {
        goto cleanup;
    }
    size_t len = strlen(line);
    while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r' || isspace((unsigned char)line[len - 1]))) {
        line[--len] = '\0';
    }

    char* p1 = strchr(line, '$');
    if (!p1) goto cleanup;
    *p1++ = '\0';
    char* p2 = strchr(p1, '$');
    if (!p2) goto cleanup;
    *p2++ = '\0';
    char* p3 = strchr(p2, '$');
    if (!p3) goto cleanup;
    *p3++ = '\0';
    if (strchr(p3, '$') != NULL) goto cleanup;
    if (strcmp(line, "sha256") != 0) goto cleanup;

    char* endp = NULL;
    unsigned long rounds = strtoul(p1, &endp, 10);
    if (!endp || *endp != '\0' || rounds == 0 || rounds > MAX_LOCK_ROUNDS) {
        goto cleanup;
    }

    size_t salt_len = 0;
    size_t expected_len = 0;
    if (!hex_decode(p2, salt, sizeof(salt), &salt_len)) goto cleanup;
    if (!hex_decode(p3, expected, sizeof(expected), &expected_len) || expected_len != 32) goto cleanup;

    derive_lock_hash(
        salt, salt_len,
        (const uint8_t*)candidate, strlen(candidate),
        (uint32_t)rounds,
        actual
    );
    ok = constant_time_eq(actual, 32, expected, 32);

cleanup:
    secure_wipe(line, sizeof(line));
    secure_wipe(salt, sizeof(salt));
    secure_wipe(expected, sizeof(expected));
    secure_wipe(actual, sizeof(actual));
    return ok;
}

static int verify_lock_candidates(const char* const* paths, size_t count, const char* candidate) {
    if (!candidate || candidate[0] == '\0' || count == 0) {
        return 0;
    }
    for (size_t i = 0; i < count; ++i) {
        const char* path = paths[i];
        struct stat st;
        if (stat(path, &st) != 0) {
            if (errno == ENOENT) {
                continue;
            }
            /* Fail closed on any stat error other than ENOENT (e.g. EACCES, ELOOP, ENOTDIR). */
            return 0;
        }
        if (!S_ISREG(st.st_mode)) {
            return 0;
        }
        FILE* f = fopen(path, "r");
        if (!f) {
            if (errno == ENOENT) {
                continue;
            }
            /* Fail closed on any fopen error other than ENOENT. */
            return 0;
        }
        int matched = verify_lock_file(f, candidate);
        fclose(f);
        return matched;
    }

    /* Every candidate path genuinely returned ENOENT: allow initial PIN "0000". */
    return constant_time_eq(
        (const uint8_t*)candidate, strlen(candidate),
        (const uint8_t*)DEFAULT_LOCK_PIN, strlen(DEFAULT_LOCK_PIN)
    );
}

PAM_EXTERN int pam_sm_authenticate(pam_handle_t* pamh, int flags, int argc, const char** argv) {
    (void)flags;

    const char* user = NULL;
    if (pam_get_user(pamh, &user, NULL) != PAM_SUCCESS || !user || user[0] == '\0') {
        return PAM_AUTH_ERR;
    }

    const char* authtok = NULL;
    int rc = pam_get_authtok(pamh, PAM_AUTHTOK, &authtok, "Password: ");
    if (rc != PAM_SUCCESS || !authtok) {
        return PAM_AUTH_ERR;
    }

    const char* argv_hash_file = parse_argv_hash_file(argc, argv);
    if (argv_hash_file) {
        const char* paths[1] = { argv_hash_file };
        return verify_lock_candidates(paths, 1, authtok) ? PAM_SUCCESS : PAM_AUTH_ERR;
    }

    char home_dir[384];
    if (!resolve_user_home(user, home_dir, sizeof(home_dir))) {
        return PAM_AUTH_ERR;
    }

    char cand_andy[512];
    char cand_fallback[512];
    int n1 = snprintf(cand_andy, sizeof(cand_andy), "%s/.config/andy/lock.hash", home_dir);
    int n2 = snprintf(cand_fallback, sizeof(cand_fallback), "%s/.config/omarchy/lock.hash", home_dir);
    if (n1 <= 0 || (size_t)n1 >= sizeof(cand_andy) || n2 <= 0 || (size_t)n2 >= sizeof(cand_fallback)) {
        return PAM_AUTH_ERR;
    }

    const char* paths[2] = { cand_andy, cand_fallback };
    return verify_lock_candidates(paths, 2, authtok) ? PAM_SUCCESS : PAM_AUTH_ERR;
}

PAM_EXTERN int pam_sm_setcred(pam_handle_t* pamh, int flags, int argc, const char** argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_SUCCESS;
}

PAM_EXTERN int pam_sm_acct_mgmt(pam_handle_t* pamh, int flags, int argc, const char** argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_SUCCESS;
}
