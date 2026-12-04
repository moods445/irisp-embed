// Minimal CLI chat example.
//
//   IRISP_BASE_URL=http://127.0.0.1:8080/v1 IRISP_MODEL=gpt-4o-mini \
//   IRISP_API_KEY=sk-... ./irisp_cpp_chat
//
// Type a prompt per line; empty line exits.
#include <cstdlib>
#include <iostream>
#include <string>

#include "irisp_embed.hpp"

int main() {
    const char *base_url = std::getenv("IRISP_BASE_URL");
    const char *model = std::getenv("IRISP_MODEL");
    const char *api_key = std::getenv("IRISP_API_KEY");
    if (base_url == nullptr || model == nullptr) {
        std::cerr << "set IRISP_BASE_URL and IRISP_MODEL\n";
        return 1;
    }

    const std::string config = std::string("{\"base_url\":\"") + base_url +
                               "\",\"model\":\"" + model + "\",\"api_key\":\"" +
                               (api_key != nullptr ? api_key : "") + "\"}";

    try {
        irisp::Agent agent(config);
        agent.set_approval([](const std::string &request, std::string &reason) {
            std::cout << "[approval] " << request << "\n允许？(y/N) ";
            std::string answer;
            std::getline(std::cin, answer);
            if (answer == "y" || answer == "Y") {
                return true;
            }
            reason = "用户在终端拒绝";
            return false;
        });

        std::string line;
        while (true) {
            std::cout << "> " << std::flush;
            if (!std::getline(std::cin, line) || line.empty()) {
                break;
            }
            const std::string result = agent.run(line, [](const std::string &event) {
                if (event.find("\"text_delta\"") != std::string::npos ||
                    event.find("\"reasoning_delta\"") != std::string::npos) {
                    std::cout << event << "\n";
                }
            });
            std::cout << "\n[result] " << result << "\n";
        }
    } catch (const std::exception &e) {
        std::cerr << "error: " << e.what() << "\n";
        return 1;
    }
    return 0;
}
