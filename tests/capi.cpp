/* SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
 * SPDX-License-Identifier: Apache-2.0
 *
 * Usage: capi++ <DIR> <URL_OF_A_MISSING_FILE> [<NAME> <URL>[,<URL>]...]...
 *
 * Fetches files as an installer would: on a thread of its own, stopped by an exception and then
 * gone on with, while the main thread throws and catches exceptions, too. */
#include "aria2l.h"

#include <atomic>
#include <exception>
#include <iostream>
#include <map>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

namespace {

struct Failure : std::runtime_error {
    using std::runtime_error::runtime_error;
};

struct Interrupted : std::exception {};

void require(bool holds, const std::string &what)
{
    if (!holds)
        throw Failure(what + " (" + aria2l_last_error() + ")");
}

struct File {
    std::string name;
    std::vector<std::string> uris;
};

using Events = std::map<aria2l_event, int>;

extern "C" void on_event(aria2l_event event, uint64_t, void *user_data)
{
    /* Caught before it reaches the library, whose frames are below. */
    try {
        throw event;
    } catch (aria2l_event thrown) {
        ++(*static_cast<Events *>(user_data))[thrown];
    }
}

class Session {
public:
    Session(const std::vector<aria2l_option> &options, Events &events)
        : session_(aria2l_new(options.data(), options.size(), on_event, &events))
    {
        require(session_ != nullptr, "no session");
    }
    Session(const Session &) = delete;
    Session &operator=(const Session &) = delete;
    ~Session() { finish(); }

    int finish()
    {
        if (session_ == nullptr)
            return 0;
        aria2l_session *session = session_;
        session_ = nullptr;
        aria2l_shutdown(session, 0);
        return aria2l_finish(session);
    }

    uint64_t add(const std::vector<std::string> &uris, const std::vector<aria2l_option> &options)
    {
        std::vector<const char *> list;
        for (const auto &uri : uris)
            list.push_back(uri.c_str());
        uint64_t id =
            aria2l_add_uri(session_, list.data(), list.size(), options.data(), options.size(), -1);
        require(id != 0, "not added");
        return id;
    }

    bool run()
    {
        int left = aria2l_run(session_, ARIA2L_RUN_ONCE);
        require(left >= 0, "cannot run");
        return left == 1;
    }

    aria2l_info info(uint64_t id)
    {
        aria2l_info info;
        require(aria2l_download(session_, id, &info) == 0, "no such download");
        return info;
    }

private:
    aria2l_session *session_;
};

/* With a `limit` in bytes a second, throws `Interrupted` once something of every file has come. */
void fetch(const std::string &dir, const std::string &missing, const std::vector<File> &files,
           const char *limit)
{
    Events events;
    std::vector<aria2l_option> options = {{"dir", dir.c_str()},
                                          {"incomplete-suffix", ".part"},
                                          {"split", "4"},
                                          {"max-connection-per-server", "2"},
                                          {"min-split-size", "256K"}};
    if (limit != nullptr)
        options.push_back({"max-overall-download-limit", limit});
    Session session(options, events);
    std::vector<uint64_t> ids;
    for (const auto &file : files)
        ids.push_back(session.add(file.uris, {{"out", file.name.c_str()}}));
    uint64_t lost = limit == nullptr ? session.add({missing}, {}) : 0;

    for (bool left = true; left;) {
        left = session.run();
        uint64_t have = 0, total = 0;
        bool all = true;
        for (uint64_t id : ids) {
            aria2l_info info = session.info(id);
            have += info.completed_length;
            total += info.total_length;
            all = all && (info.completed_length > 0 || info.status == ARIA2L_COMPLETE);
        }
        std::cerr << have << " of " << total << " bytes\n";
        if (limit != nullptr && all)
            throw Interrupted();
    }

    for (uint64_t id : ids) {
        aria2l_info info = session.info(id);
        require(info.status == ARIA2L_COMPLETE && info.error_code == 0, info.error_message);
        require(info.completed_length == info.total_length, "a length is wrong");
    }
    aria2l_info info = session.info(lost);
    require(info.status == ARIA2L_ERROR && info.error_code == 3, "the missing file is not");
    require(info.error_message[0] != 0, "an error without a message");
    std::cerr << "missing: " << info.error_message << '\n';
    int count = static_cast<int>(files.size());
    require(events[ARIA2L_EVENT_START] == count + 1, "starts");
    require(events[ARIA2L_EVENT_COMPLETE] == count, "ends");
    require(events[ARIA2L_EVENT_ERROR] == 1, "errors");
    require(session.finish() == 3, "the session forgot the error");
}

void install(const std::string &dir, const std::string &missing, const std::vector<File> &files)
{
    Events events;
    try {
        Session session({{"split", "none"}}, events);
        throw std::logic_error("a wrong option was taken");
    } catch (const Failure &failure) {
        std::cerr << failure.what() << '\n';
        require(std::string(failure.what()).find("split") != std::string::npos, "wrong message");
    }

    bool interrupted = false;
    try {
        fetch(dir, missing, files, "200K");
    } catch (const Interrupted &) {
        interrupted = true;
    }
    require(interrupted, "it was not stopped");
    fetch(dir, missing, files, nullptr);
}

} // namespace

int main(int argc, char **argv)
try {
    if (argc < 5 || argc % 2 == 0)
        throw std::invalid_argument("wrong arguments");
    std::vector<File> files;
    for (int i = 3; i < argc; i += 2) {
        File file{argv[i], {}};
        std::istringstream uris(argv[i + 1]);
        for (std::string uri; std::getline(uris, uri, ',');)
            file.uris.push_back(uri);
        files.push_back(file);
    }

    std::exception_ptr failure;
    std::atomic<bool> done{false};
    std::thread installer([&] {
        try {
            install(argv[1], argv[2], files);
        } catch (...) {
            failure = std::current_exception();
        }
        done = true;
    });
    unsigned long thrown = 0, caught = 0;
    while (!done) {
        try {
            throw std::to_string(++thrown);
        } catch (const std::string &text) {
            caught += text == std::to_string(thrown);
        }
        std::this_thread::yield();
    }
    installer.join();
    if (failure)
        std::rethrow_exception(failure);
    require(thrown > 0 && caught == thrown, "an exception was lost");
    std::cout << "fine" << std::endl;
    return 0;
} catch (const std::exception &error) {
    std::cout << "failed: " << error.what() << std::endl;
    return 1;
}
