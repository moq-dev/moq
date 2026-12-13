/* Negative controls for `just c sanitize`: each mode commits one fault that exactly one sanitizer
 * reports, and exits 0 if nothing does, so a lane that stopped instrumenting fails instead of
 * passing silently. */

#include <moq/moq.h>

#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv)
{
	const char *mode = argc == 2 ? argv[1] : "";
	if (strcmp(mode, "leak") == 0) {
		/* A handle the caller never frees, allocated across the FFI boundary. */
		moq_origin_config config = moq_origin_config_default();
		moq_origin_producer *volatile leaked = moq_origin_producer_new(&config);
		leaked = NULL;
		(void)leaked;
		return 0;
	}
	if (strcmp(mode, "overflow") == 0) {
		char *volatile buffer = malloc(8);
		/* argc keeps the index opaque to the compiler. */
		int read = buffer[argc + 6];
		free(buffer);
		return read & 0;
	}
	if (strcmp(mode, "undefined") == 0) {
		volatile int base = INT_MAX;
		/* Stored, so the compiler cannot fold the overflowing sum away. */
		volatile int sum = base + argc;
		(void)sum;
		return 0;
	}
	fprintf(stderr, "usage: %s leak|overflow|undefined\n", argv[0]);
	return 2;
}
