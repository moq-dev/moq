// libmoq 0.6 code still compiles against the 0.22 header: the renamed encoder
// kind and its field are deprecated aliases with the new values and storage.
// Delete with the aliases at the next breaking libmoq release.
#include <moq.h>

#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>

// The aliases are deprecated; this fixture uses them on purpose.
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"

_Static_assert(offsetof(moq_video_encoder_output, kind) == offsetof(moq_video_encoder_output, backend),
               "kind shares backend's storage");
_Static_assert(sizeof(((moq_video_encoder_output *)0)->kind) == sizeof(uint32_t), "kind is a uint32_t");
_Static_assert(MOQ_VIDEO_ENCODER_KIND_AUTO == MOQ_VIDEO_ENCODER_BACKEND_AUTO, "AUTO");
_Static_assert(MOQ_VIDEO_ENCODER_KIND_HARDWARE == MOQ_VIDEO_ENCODER_BACKEND_HARDWARE, "HARDWARE");
_Static_assert(MOQ_VIDEO_ENCODER_KIND_SOFTWARE == MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE, "SOFTWARE");
_Static_assert(MOQ_VIDEO_ENCODER_KIND_NAMED == MOQ_VIDEO_ENCODER_BACKEND_NAMED, "NAMED");
_Static_assert(offsetof(moq_datagram, sequence) > offsetof(moq_datagram, timestamp), "sequence is appended");

int main(void) {
    // A 0.6 designated initializer sets the new field.
    moq_video_encoder_output output = {.codec = MOQ_VIDEO_CODEC_H264, .kind = MOQ_VIDEO_ENCODER_KIND_SOFTWARE};
    moq_video_encoder_kind kind = output.backend;
    if (kind != MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE) {
        fprintf(stderr, "kind did not set backend\n");
        abort();
    }

    // And the new initializer reads back through the old name.
    output = (moq_video_encoder_output){.codec = MOQ_VIDEO_CODEC_H264, .backend = MOQ_VIDEO_ENCODER_BACKEND_NAMED};
    if (output.kind != MOQ_VIDEO_ENCODER_KIND_NAMED) {
        fprintf(stderr, "backend did not read back as kind\n");
        abort();
    }

    fprintf(stderr, "C 0.6 aliases passed\n");
    return 0;
}
