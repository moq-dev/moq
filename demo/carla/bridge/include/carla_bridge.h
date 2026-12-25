/*
 * The CARLA demo's GPU video bridge, as the CARLA plugin sees it.
 *
 * A source is one camera. The plugin allocates `slots` exportable Vulkan
 * images on Unreal's device, each a 2D image of the capture size in R8G8B8A8
 * or B8G8R8A8 UNORM with one mip level, array layer and sample, no create
 * flags, VK_SHARING_MODE_EXCLUSIVE, VK_IMAGE_TILING_OPTIMAL, and usage
 * TRANSFER_DST | SAMPLED | STORAGE, bound at offset 0 to a dedicated
 * allocation exported with VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT. Each
 * image has a timeline semaphore exported as an opaque fd and starting at 0.
 * The encoder imports both on its own device, so the image changes hands with
 * a queue family ownership transfer through VK_QUEUE_FAMILY_EXTERNAL. Per
 * rendered frame, on the RHI thread:
 *
 *   CarlaBridgeAcquired a;
 *   if (carla_bridge_source_wanted(source) &&
 *       carla_bridge_source_acquire(source, &a) == 1) {
 *     submit, in order on one queue:
 *       unless a.previous is CARLA_BRIDGE_SLOT_FRESH:
 *         wait timeline[a.slot] >= a.wait
 *         -> acquire image[a.slot] from VK_QUEUE_FAMILY_EXTERNAL,
 *            GENERAL -> GENERAL
 *       barrier (after every earlier use of the render target on this queue)
 *       -> copy the render target into image[a.slot]
 *       -> transition image[a.slot] to GENERAL
 *       -> release image[a.slot] to VK_QUEUE_FAMILY_EXTERNAL, GENERAL -> GENERAL
 *       -> signal timeline[a.slot] = a.ready
 *     carla_bridge_source_submit(source, a.slot, frame, timestamp_us);
 *   }
 *
 * Every barrier covers the whole color subresource. The producer then leaves
 * the image and its timeline alone until it acquires the slot again.
 *
 * Nothing here blocks except carla_bridge_source_close. Functions returning
 * int report -1 on failure with a message in carla_bridge_error(). A producer
 * that cannot go on, whether for such an error or its own (a failed copy or
 * submission), reports it with carla_bridge_source_fail, which the worker
 * sees as the stream failing, then closes the source.
 *
 * This file has two identical copies: moq's
 * demo/carla/bridge/include/carla_bridge.h, which the bridge library
 * implements, and https://github.com/moq-dev/carla's include/carla_bridge.h,
 * which the plugin compiles against. Change both together; the simulator
 * image build refuses a mismatch.
 */

#ifndef CARLA_BRIDGE_H
#define CARLA_BRIDGE_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Bumped whenever a declaration or its contract changes incompatibly. */
#define CARLA_BRIDGE_ABI_VERSION 1u

/*
 * The CARLA_BRIDGE_ABI_VERSION the loaded library was built with. Call it
 * before anything else here, and use nothing else if it differs from the
 * header's or the symbol is missing. Never fails.
 */
uint32_t carla_bridge_abi_version(void);

typedef struct CarlaBridgeSource CarlaBridgeSource;

#define CARLA_BRIDGE_RGBA 0u
#define CARLA_BRIDGE_BGRA 1u

/*
 * Register a camera of stream `stream` (the worker's broadcast, e.g.
 * "truck1/front"). The first call in a process starts the bridge listening on
 * `socket`, which fails while another process's bridge holds that path; later
 * calls must name the same path. `device_uuid` and `driver_uuid` are the
 * 16-byte VkPhysicalDeviceIDProperties::deviceUUID and ::driverUUID of the
 * rendering device; every camera of a stream renders on one device. Returns
 * NULL on failure.
 */
CarlaBridgeSource *carla_bridge_source_open(const char *socket, const char *stream, const uint8_t *device_uuid,
					    const uint8_t *driver_uuid, uint32_t width, uint32_t height, uint32_t channels,
					    uint32_t slots);

/*
 * Import slot `slot`'s image memory and timeline semaphore, each exported as an
 * opaque fd. Both descriptors are consumed whatever the result.
 * `allocation_size` is the whole VkDeviceMemory size and `memory_type` the
 * VkMemoryAllocateInfo::memoryTypeIndex it was allocated from; an opaque
 * import must repeat both.
 */
int carla_bridge_source_import(CarlaBridgeSource *source, uint32_t slot, int memory_fd, int timeline_fd,
			       uint64_t allocation_size, uint32_t memory_type);

/* Whether the stream wants this camera's pictures now: render only if so. */
bool carla_bridge_source_wanted(const CarlaBridgeSource *source);

/* How a slot's previous use ended, in CarlaBridgeAcquired::previous. */
/* Never handed over: the image is still the producer's, in UNDEFINED. */
#define CARLA_BRIDGE_SLOT_FRESH 0u
/* The encoder read it, then signalled `wait` once done. */
#define CARLA_BRIDGE_SLOT_ENCODED 1u
/* No encoder wanted it: `wait` is the producer's own last `ready` signal. */
#define CARLA_BRIDGE_SLOT_SKIPPED 2u

typedef struct CarlaBridgeAcquired {
	uint32_t slot;
	/* A CARLA_BRIDGE_SLOT_* value. */
	uint32_t previous;
	/*
	 * The timeline value to wait for before reacquiring the image from
	 * VK_QUEUE_FAMILY_EXTERNAL, or 0 for a fresh slot.
	 */
	uint64_t wait;
	/* The timeline value the copy's submission signals once it released the image. */
	uint64_t ready;
} CarlaBridgeAcquired;

/*
 * Take an idle slot. Returns 1 with `acquired` filled in, 0 when every slot is
 * busy (drop this picture), or -1.
 */
int carla_bridge_source_acquire(CarlaBridgeSource *source, CarlaBridgeAcquired *acquired);

/*
 * Hand an acquired slot to the encoder once its submission, from the wait to
 * the `ready` signal, is queued. `frame` is CARLA's frame counter and
 * `timestamp_us` the simulation time of the picture.
 */
int carla_bridge_source_submit(CarlaBridgeSource *source, uint32_t slot, uint64_t frame, uint64_t timestamp_us);

/*
 * The producer can no longer feed this camera, for `message`. The stream stops
 * wanting it and fails the worker's session for the stream, and every session
 * opened on it until another camera registers; close the source next. Never
 * blocks.
 */
int carla_bridge_source_fail(CarlaBridgeSource *source, const char *message);

/*
 * Return an acquired slot the producer queued no work for, when recording
 * failed; its previous use still says what the next acquire waits for. A
 * producer that queued any of the slot's sequence fails the source instead.
 */
int carla_bridge_source_cancel(CarlaBridgeSource *source, uint32_t slot);

/*
 * Stop the camera and free `source`. Blocks until the encoders have finished
 * with every slot. The producer's own last copy into a slot may still be in
 * flight, such as one no encoder took: wait for each slot's last `ready`
 * signal before destroying its image and semaphore.
 */
void carla_bridge_source_close(CarlaBridgeSource *source);

/* The calling thread's last error, valid until its next bridge call. */
const char *carla_bridge_error(void);

#ifdef __cplusplus
}
#endif

#endif
