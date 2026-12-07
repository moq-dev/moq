// SPDX-License-Identifier: GPL-2.0-or-later
#pragma once

#include <charconv>
#include <optional>
#include <string>
#include <string_view>

// Relay URLs can embed credentials (userinfo) or a query/path token, and OBS
// logs are frequently shared for support. Reduce a URL to scheme://host[:port]
// for logging so secrets never reach persistent logs.
inline std::string MoQRedactUrl(const std::string &url)
{
	if (url.empty())
		return "(empty)";

	size_t scheme = url.find("://");
	std::string prefix = (scheme == std::string::npos) ? "" : url.substr(0, scheme + 3);
	size_t rest = (scheme == std::string::npos) ? 0 : scheme + 3;

	// The authority ends at the first '/', '?' or '#'.
	size_t auth_end = url.find_first_of("/?#", rest);
	std::string authority = url.substr(rest, auth_end == std::string::npos ? std::string::npos : auth_end - rest);

	// Drop any userinfo (user:pass@). Use the last '@' so an unescaped '@' in a
	// password can't leave part of it behind.
	size_t at = authority.rfind('@');
	if (at != std::string::npos)
		authority = authority.substr(at + 1);

	return prefix + authority;
}

inline std::string MoQRedactUrl(const char *url)
{
	if (!url || !*url)
		return "(null)";
	return MoQRedactUrl(std::string(url));
}

// The relay interprets query keys and values as form-encoded UTF-8.
inline std::string MoQFormDecode(std::string_view input)
{
	std::string result;
	for (size_t i = 0; i < input.size(); ++i) {
		if (input[i] == '%' && input.size() - i >= 3) {
			unsigned char byte;
			const char *end = input.data() + i + 3;
			auto hex = std::from_chars(end - 2, end, byte, 16);
			if (hex.ec == std::errc{} && hex.ptr == end) {
				result += static_cast<char>(byte);
				i += 2;
				continue;
			}
		}
		result += input[i] == '+' ? ' ' : input[i];
	}
	return result;
}

inline std::optional<std::string> MoQQueryValue(std::string_view target, std::string_view key)
{
	auto start = target.find('?');
	if (start == target.npos)
		return {};
	auto query = target.substr(start + 1);
	while (!query.empty()) {
		auto end = query.find('&');
		auto pair = query.substr(0, end);
		auto eq = pair.find('=');
		if (MoQFormDecode(pair.substr(0, eq)) == key)
			return eq == pair.npos ? std::string{} : MoQFormDecode(pair.substr(eq + 1));
		if (end == query.npos)
			break;
		query.remove_prefix(end + 1);
	}
	return {};
}
