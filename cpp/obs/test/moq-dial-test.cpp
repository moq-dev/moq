// SPDX-License-Identifier: GPL-2.0-or-later
#include "moq-dial.h"
#include "moq-url.h"

#include <cassert>
#include <cstdio>

int main()
{
	for (const char *scheme : {"http", "ws", "tcp", "TCP", "Http", "Ws"})
		assert(MoQDial::IsCleartext(scheme));
	for (const char *scheme : {"https", "wss", "moqt", "moql", "HTTPS"})
		assert(!MoQDial::IsCleartext(scheme));
	assert(MoQQueryValue("https://relay/?%6a%77t=expired", "jwt") == "expired");
	assert(MoQQueryValue("/?jwt=", "jwt").has_value());
	assert(MoQQueryValue("/?jwt", "jwt").has_value());
	assert(!MoQQueryValue("/?other=jwt%3Dfoo", "jwt"));
	assert(MoQQueryValue("/?a=b#c&jwt=embedded", "jwt") == "embedded");
	std::puts("publish tokens reject cleartext network schemes: ok");
}
