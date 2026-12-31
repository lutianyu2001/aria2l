/* SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
 * SPDX-License-Identifier: Apache-2.0
 *
 * The C interface of aria2l, built with `cargo build --release --features capi`.
 *
 * A session is used by one thread at a time. Text is UTF-8 and ends in a zero byte. The
 * library copies what it is given.
 */
#ifndef ARIA2L_H
#define ARIA2L_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct aria2l_session aria2l_session;

typedef struct {
    const char *name;
    const char *value;
} aria2l_option;

typedef enum {
    ARIA2L_EVENT_START = 1,
    ARIA2L_EVENT_PAUSE,
    ARIA2L_EVENT_STOP,
    ARIA2L_EVENT_COMPLETE,
    ARIA2L_EVENT_ERROR
} aria2l_event;

typedef enum {
    ARIA2L_ACTIVE,
    ARIA2L_WAITING,
    ARIA2L_PAUSED,
    ARIA2L_COMPLETE,
    ARIA2L_ERROR,
    ARIA2L_REMOVED
} aria2l_status;

typedef enum {
    /* Return when no download is left. */
    ARIA2L_RUN_DEFAULT,
    /* Return after a second at most. */
    ARIA2L_RUN_ONCE
} aria2l_run_mode;

typedef struct {
    size_t active;
    size_t waiting;
    size_t stopped;
    uint64_t speed;
} aria2l_stat;

typedef struct {
    aria2l_status status;
    /* 0 while it is not known. */
    uint64_t total_length;
    uint64_t completed_length;
    uint64_t speed;
    size_t connections;
    /* 0 unless the download failed. */
    int error_code;
    /* Empty when there is none. Both texts stay valid until the next call of
     * `aria2l_download` or `aria2l_finish` for this session. */
    const char *error_message;
    const char *path;
} aria2l_info;

/* Called on the thread that calls the session. It must not call the session itself. A C++
 * exception that leaves it ends the program. */
typedef void (*aria2l_callback)(aria2l_event event, uint64_t id, void *user_data);

/* The message of the last call that failed on this thread. */
const char *aria2l_last_error(void);

/* `callback` may be NULL. Returns NULL on an error. */
aria2l_session *aria2l_new(const aria2l_option *options, size_t option_count,
                           aria2l_callback callback, void *user_data);

/* Queues one file that every URI names, at `position` in the queue, or at its end if that is
 * negative. Returns the id of the download, 0 on an error. */
uint64_t aria2l_add_uri(aria2l_session *session, const char *const *uris,
                        size_t uri_count, const aria2l_option *options,
                        size_t option_count, int position);

/* Returns 1 while downloads are left, 0 when none is, -1 on an error. */
int aria2l_run(aria2l_session *session, aria2l_run_mode mode);

/* Writes at most `capacity` ids and returns how many downloads are active. */
size_t aria2l_active_downloads(const aria2l_session *session, uint64_t *ids,
                               size_t capacity);

/* The functions from here on return 0, or -1 on an error. */
int aria2l_global_stat(const aria2l_session *session, aria2l_stat *stat);
int aria2l_download(aria2l_session *session, uint64_t id, aria2l_info *info);
int aria2l_pause(aria2l_session *session, uint64_t id, int force);
int aria2l_unpause(aria2l_session *session, uint64_t id);
int aria2l_remove(aria2l_session *session, uint64_t id, int force);
int aria2l_change_option(aria2l_session *session, uint64_t id,
                         const aria2l_option *options, size_t option_count);
int aria2l_change_global_option(aria2l_session *session,
                                const aria2l_option *options, size_t option_count);
int aria2l_shutdown(aria2l_session *session, int force);

/* Ends and frees the session. Returns the code of the last error of a download, 0 for none.
 * Without `aria2l_shutdown` before, what still runs is stopped as with `force`. */
int aria2l_finish(aria2l_session *session);

#ifdef __cplusplus
}
#endif

#endif
