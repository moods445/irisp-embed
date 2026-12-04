// Smoke test: create -> register tool -> run -> cancel -> free.
// Pass a mock server base URL as argv[1] to exercise the full loop:
//   ./irisp_cpp_smoke http://127.0.0.1:PORT/v1
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <thread>

#include "irisp_embed.hpp"

namespace {

int failures = 0;

void check(bool condition, const std::string &what) {
    if (!condition) {
        ++failures;
        std::fprintf(stderr, "FAIL: %s\n", what.c_str());
    } else {
        std::printf("ok: %s\n", what.c_str());
    }
}

std::string config_json(const std::string &base_url) {
    const char *model = std::getenv("IRISP_MODEL");
    return std::string("{\"base_url\":\"") + base_url + "\",\"model\":\"" +
           (model != nullptr ? model : "mock-model") +
           "\",\"tools\":{\"builtin\":false},\"timeout_ms\":20000}";
}

}  // namespace

int main(int argc, char **argv) {
    const std::string base_url = argc > 1 ? argv[1] : "http://127.0.0.1:1/v1";
    const bool online = argc > 1;

    {
        irisp::Agent agent(config_json(base_url));
        agent.register_tool(
            R"({"name":"echo","description":"echo","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}})",
            [](const std::string &args) { return args; });

        const std::string names = agent.tool_names();
        check(names.find("echo") != std::string::npos, "host tool is registered");

        if (online) {
            std::atomic<int> events{0};
            const std::string result = agent.run(
                R"(USE_TOOL:echo:{"text":"cpp"})",
                [&events](const std::string &) { events.fetch_add(1); });
            check(result.find("\"text\"") != std::string::npos, "run returns result json");
            check(result.find("tool result:") != std::string::npos, "tool round trip completed");
            check(events.load() > 0, "events were delivered");

            std::thread canceller([&agent] {
                std::this_thread::sleep_for(std::chrono::milliseconds(200));
                agent.cancel();
            });
            const std::string cancelled = agent.run("CANCEL");
            canceller.join();
            check(cancelled.find("\"cancelled\":true") != std::string::npos,
                  "cancel is reported: " + cancelled);

            // BUG-002: replacing the approval callback while a run is active
            // must not free the slot the run may still reach.
            std::atomic<bool> stop{false};
            std::thread swapper([&agent, &stop] {
                while (!stop.load()) {
                    agent.set_approval([](const std::string &, std::string &) { return true; });
                    std::this_thread::sleep_for(std::chrono::milliseconds(1));
                }
            });
            const std::string swapped = agent.run("CANCEL");
            stop.store(true);
            swapper.join();
            check(swapped.find("echo:") != std::string::npos,
                  "replacing approval during a run is safe");
        }

        agent.reset();
        check(agent.history() == "[]", "reset clears history");
    }

    if (failures == 0) {
        std::printf("smoke: all checks passed\n");
        return 0;
    }
    std::fprintf(stderr, "smoke: %d check(s) failed\n", failures);
    return 1;
}
