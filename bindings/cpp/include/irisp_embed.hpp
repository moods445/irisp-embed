// Thin RAII wrapper over the C ABI. Header-only, C++17, no dependencies.
#ifndef IRISP_EMBED_HPP
#define IRISP_EMBED_HPP

#include <atomic>
#include <condition_variable>
#include <functional>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

#include "irisp_embed.h"

namespace irisp {

inline std::string take_string(char *text) {
    if (text == nullptr) {
        return {};
    }
    std::string value(text);
    irisp_string_free(text);
    return value;
}

class Agent {
public:
    using ToolHandler = std::function<std::string(const std::string &)>;
    using ApprovalHandler = std::function<bool(const std::string &, std::string &)>;

    explicit Agent(const std::string &config_json) {
        char *error = nullptr;
        handle_ = irisp_agent_new(config_json.c_str(), &error);
        if (handle_ == nullptr) {
            std::string message = take_string(error);
            throw std::runtime_error(message.empty() ? "failed to create agent" : message);
        }
    }

    Agent(const Agent &) = delete;
    Agent &operator=(const Agent &) = delete;

    Agent(Agent &&other) noexcept
        : handle_(other.handle_),
          tool_slots_(std::move(other.tool_slots_)),
          approval_slots_(std::move(other.approval_slots_)),
          running_(other.running_.load()) {
        other.handle_ = nullptr;
    }

    ~Agent() {
        if (handle_ != nullptr) {
            // A run may still hold the old callback slots; cancel it and wait
            // for the run thread to return before releasing them.
            if (running_.load()) {
                irisp_agent_cancel(handle_);
                std::unique_lock<std::mutex> lock(run_mutex_);
                run_cv_.wait(lock, [this] { return !running_.load(); });
            }
            irisp_agent_free(handle_);
        }
    }

    void register_tool(const std::string &spec_json, ToolHandler handler) {
        auto slot = std::make_shared<ToolHandler>(std::move(handler));
        char *error = nullptr;
        const int code = irisp_agent_register_tool(handle_, spec_json.c_str(), &Agent::tool_trampoline,
                                                   slot.get(), &error);
        if (code != 0) {
            throw std::runtime_error(take_string(error));
        }
        // The core keeps the raw pointer, so the slot must outlive this call.
        std::lock_guard<std::mutex> lock(slots_mutex_);
        tool_slots_.push_back(std::move(slot));
    }

    void set_approval(ApprovalHandler handler) {
        auto slot = std::make_shared<ApprovalHandler>(std::move(handler));
        char *error = nullptr;
        const int code = irisp_agent_set_approval(handle_, &Agent::approval_trampoline, slot.get(), &error);
        if (code != 0) {
            throw std::runtime_error(take_string(error));
        }
        // Keep the previous slot alive: a run that already cloned the old
        // callback may still invoke it after the replacement.
        std::lock_guard<std::mutex> lock(slots_mutex_);
        approval_slots_.push_back(std::move(slot));
    }

    std::string run(const std::string &prompt,
                    const std::function<void(const std::string &)> &on_event = nullptr) {
        running_.store(true);
        RunningGuard guard{&running_, &run_mutex_, &run_cv_};
        std::string collected;
        EventBridge bridge{&on_event, &collected};
        char *result = nullptr;
        char *error = nullptr;
        const int code = irisp_agent_run(handle_, prompt.c_str(), &Agent::event_trampoline, &bridge,
                                         &result, &error);
        if (code != 0) {
            throw std::runtime_error(take_string(error));
        }
        return take_string(result);
    }

    void cancel() { irisp_agent_cancel(handle_); }
    void reset() { irisp_agent_reset(handle_); }
    std::string tool_names() { return take_string(irisp_agent_tool_names(handle_)); }
    std::string history() { return take_string(irisp_agent_history(handle_)); }

private:
    struct RunningGuard {
        std::atomic<bool> *flag;
        std::mutex *mutex;
        std::condition_variable *cv;
        ~RunningGuard() {
            {
                std::lock_guard<std::mutex> lock(*mutex);
                flag->store(false);
            }
            cv->notify_all();
        }
    };

    struct EventBridge {
        const std::function<void(const std::string &)> *on_event;
        std::string *last;
    };

    static void event_trampoline(void *user_data, const char *event_json) {
        auto *bridge = static_cast<EventBridge *>(user_data);
        if (bridge->last != nullptr && event_json != nullptr) {
            *bridge->last = event_json;
        }
        if (bridge->on_event != nullptr && *bridge->on_event) {
            (*bridge->on_event)(std::string(event_json == nullptr ? "" : event_json));
        }
    }

    static int32_t tool_trampoline(void *user_data, const char *args_json,
                                   char **out_result_json, char **out_error_json) {
        auto *handler = static_cast<ToolHandler *>(user_data);
        try {
            std::string result = (*handler)(args_json == nullptr ? "{}" : args_json);
            *out_result_json = irisp_string_new(result.c_str());
            return 0;
        } catch (const std::exception &e) {
            *out_error_json = irisp_string_new(e.what());
            return 1;
        } catch (...) {
            *out_error_json = irisp_string_new("tool handler threw a non-standard exception");
            return 1;
        }
    }

    static int32_t approval_trampoline(void *user_data, const char *request_json,
                                       char **out_reason_json) {
        auto *handler = static_cast<ApprovalHandler *>(user_data);
        std::string reason;
        try {
            if ((*handler)(request_json == nullptr ? "{}" : request_json, reason)) {
                return 1;
            }
        } catch (const std::exception &e) {
            reason = e.what();
        } catch (...) {
            reason = "approval handler threw a non-standard exception";
        }
        if (!reason.empty()) {
            *out_reason_json = irisp_string_new(reason.c_str());
        }
        return 0;
    }

    irisp_agent_t handle_{nullptr};
    // Keep every callback slot alive for the agent's lifetime; the core only
    // stores the raw user_data pointer handed to it. Old approval slots are
    // never freed early because an in-flight run may still call them.
    std::mutex slots_mutex_;
    std::vector<std::shared_ptr<ToolHandler>> tool_slots_;
    std::vector<std::shared_ptr<ApprovalHandler>> approval_slots_;
    std::atomic<bool> running_{false};
    std::mutex run_mutex_;
    std::condition_variable run_cv_;
};

}  // namespace irisp

#endif  // IRISP_EMBED_HPP
