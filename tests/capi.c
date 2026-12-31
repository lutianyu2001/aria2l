/* SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
 * SPDX-License-Identifier: Apache-2.0
 *
 * Usage: capi <DIR> <URL> <URL_OF_A_MISSING_FILE> */
#include "aria2l.h"

#include <stdio.h>
#include <string.h>

#ifdef _WIN32
#define SEPARATOR "\\"
#else
#define SEPARATOR "/"
#endif

#define CHECK(test)                                                                    \
    do {                                                                               \
        if (!(test)) {                                                                 \
            printf("line %d: %s (%s)\n", __LINE__, #test, aria2l_last_error());    \
            return 1;                                                                  \
        }                                                                              \
    } while (0)

static int events[6];

static void on_event(aria2l_event event, uint64_t id, void *user_data)
{
    (void)id;
    events[event] += *(int *)user_data;
}

int main(int argc, char **argv)
{
    CHECK(argc == 4);
    int one = 1;
    aria2l_option bad = {"split", "none"};
    CHECK(aria2l_new(&bad, 1, NULL, NULL) == NULL);
    CHECK(strstr(aria2l_last_error(), "split") != NULL);

    aria2l_option options[] = {{"dir", argv[1]},
                                   {"all-proxy", ""},
                                   {"http-proxy", ""},
                                   {"max-concurrent-downloads", "1"}};
    aria2l_session *session = aria2l_new(options, 4, on_event, &one);
    CHECK(session != NULL);

    const char *uris[] = {argv[3], argv[2]};
    aria2l_option out = {"out", "right"};
    uint64_t right = aria2l_add_uri(session, uris, 2, &out, 1, -1);
    CHECK(right != 0);
    uint64_t missing = aria2l_add_uri(session, &uris[0], 1, NULL, 0, 0);
    CHECK(missing != 0);
    CHECK(aria2l_add_uri(session, NULL, 1, NULL, 0, -1) == 0);
    CHECK(aria2l_add_uri(session, uris, 0, NULL, 0, -1) == 0);
    CHECK(aria2l_pause(session, right, 0) == 0);
    CHECK(aria2l_unpause(session, right) == 0);
    CHECK(aria2l_unpause(session, right) == -1);
    CHECK(aria2l_change_option(session, right, &bad, 1) == -1);
    CHECK(aria2l_change_global_option(session, options, 4) == 0);

    int left;
    while ((left = aria2l_run(session, ARIA2L_RUN_ONCE)) == 1) {
        uint64_t ids[2];
        CHECK(aria2l_active_downloads(session, ids, 2) <= 1);
    }
    CHECK(left == 0);

    aria2l_info info;
    CHECK(aria2l_download(session, 99, &info) == -1);
    CHECK(aria2l_download(session, right, &info) == 0);
    CHECK(info.status == ARIA2L_COMPLETE && info.error_code == 0);
    CHECK(info.completed_length == info.total_length && info.total_length == 100000);
    CHECK(info.error_message[0] == 0 && strstr(info.path, SEPARATOR "right") != NULL);
    CHECK(aria2l_download(session, missing, &info) == 0);
    CHECK(info.status == ARIA2L_ERROR && info.error_code == 3);
    CHECK(info.error_message[0] != 0);
    CHECK(aria2l_remove(session, missing, 0) == -1);

    aria2l_stat stat;
    CHECK(aria2l_global_stat(session, &stat) == 0);
    CHECK(stat.active == 0 && stat.waiting == 0 && stat.stopped == 2);
    CHECK(events[ARIA2L_EVENT_START] == 2 && events[ARIA2L_EVENT_PAUSE] == 1);
    CHECK(events[ARIA2L_EVENT_COMPLETE] == 1 && events[ARIA2L_EVENT_ERROR] == 1);
    CHECK(aria2l_shutdown(session, 0) == 0);
    CHECK(aria2l_finish(session) == 3);
    CHECK(aria2l_finish(NULL) == -1);
    puts("fine");
    return 0;
}
