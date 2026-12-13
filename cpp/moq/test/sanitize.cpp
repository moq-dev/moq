// Negative controls for `just cpp sanitize`: each mode commits one fault that exactly one
// sanitizer reports, and exits 0 if nothing does, so a lane that stopped instrumenting fails
// instead of passing silently.

#include <moq/moq.hpp>

#include <climits>
#include <cstdio>
#include <cstring>

int main(int argc, char **argv)
{
	const char *mode = argc == 2 ? argv[1] : "";
	if (std::strcmp(mode, "leak") == 0) {
		// A handle the caller never releases, holding a moq-ffi object across the boundary.
		auto *volatile leaked = new auto(moq::OriginProducer::init({}));
		leaked = nullptr;
		(void)leaked;
		return 0;
	}
	if (std::strcmp(mode, "overflow") == 0) {
		auto *volatile buffer = new char[8]();
		// argc keeps the index opaque to the compiler.
		int read = buffer[argc + 6];
		delete[] buffer;
		return read & 0;
	}
	if (std::strcmp(mode, "undefined") == 0) {
		volatile int base = INT_MAX;
		// Stored, so the compiler cannot fold the overflowing sum away.
		volatile int sum = base + argc;
		(void)sum;
		return 0;
	}
	std::fprintf(stderr, "usage: %s leak|overflow|undefined\n", argv[0]);
	return 2;
}
