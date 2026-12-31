/* Exercises the installed package end to end over a real QUIC session from plain C: a returned
 * error, a loopback connect naming the package, a frame read through a callback, a cancelled
 * read, a retrying first dial's state, a callback in flight at shutdown, and every callback run
 * on this thread through a custom dispatcher. With an argument, it commits one fault instead
 * (see fault). */

/* clock_gettime and the pthread timed wait under strict C11. */
#define _POSIX_C_SOURCE 200809L

#include <moq/moq.h>

#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#include <time.h>
#endif

/* Unlike assert, this survives a release build. */
#define CHECK(expr)                                                                \
    do {                                                                           \
        if (!(expr)) {                                                             \
            fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #expr); \
            abort();                                                               \
        }                                                                          \
    } while (0)

/* Unwraps a call the probe expects to succeed. */
static void ok(moq_error *error, const char *what)
{
	if (error) {
		fprintf(stderr, "%s failed: %s\n", what, moq_error_message(error));
		abort();
	}
}

/* The host loop: a queue of work that only the main thread runs. */
typedef struct node {
	moq_work *work;
	struct node *next;
} node;

static struct {
#ifdef _WIN32
	SRWLOCK lock;
	CONDITION_VARIABLE ready;
#else
	pthread_mutex_t lock;
	pthread_cond_t ready;
#endif
	node *head;
	node *tail;
	bool closed;
} loop;

static void loop_lock(void)
{
#ifdef _WIN32
	AcquireSRWLockExclusive(&loop.lock);
#else
	pthread_mutex_lock(&loop.lock);
#endif
}

static void loop_unlock(void)
{
#ifdef _WIN32
	ReleaseSRWLockExclusive(&loop.lock);
#else
	pthread_mutex_unlock(&loop.lock);
#endif
}

/* Waits up to `ms` for a signal; the caller holds the lock. */
static void loop_wait(int ms)
{
#ifdef _WIN32
	SleepConditionVariableSRW(&loop.ready, &loop.lock, (DWORD)ms, 0);
#else
	struct timespec until;
	clock_gettime(CLOCK_REALTIME, &until);
	until.tv_sec += ms / 1000;
	until.tv_nsec += (long)(ms % 1000) * 1000000L;
	if (until.tv_nsec >= 1000000000L) {
		until.tv_sec++;
		until.tv_nsec -= 1000000000L;
	}
	pthread_cond_timedwait(&loop.ready, &loop.lock, &until);
#endif
}

/* Called from any thread. */
static bool loop_dispatch(void *user_data, moq_work *work)
{
	(void)user_data;
	node *item = malloc(sizeof(node));
	CHECK(item);
	item->work = work;
	item->next = NULL;
	loop_lock();
	if (loop.closed) {
		loop_unlock();
		free(item);
		return false;
	}
	if (loop.tail) {
		loop.tail->next = item;
	} else {
		loop.head = item;
	}
	loop.tail = item;
#ifdef _WIN32
	WakeConditionVariable(&loop.ready);
#else
	pthread_cond_signal(&loop.ready);
#endif
	loop_unlock();
	return true;
}

static node *loop_pop(void)
{
	node *item = loop.head;
	if (item) {
		loop.head = item->next;
		if (!loop.head) {
			loop.tail = NULL;
		}
	}
	return item;
}

/* Refuses new work and runs what was accepted. */
static void loop_shutdown(void *user_data)
{
	(void)user_data;
	loop_lock();
	loop.closed = true;
	loop_unlock();
	for (;;) {
		loop_lock();
		node *item = loop_pop();
		loop_unlock();
		if (!item) {
			return;
		}
		moq_work_run(item->work);
		free(item);
	}
}

/* Runs work on this thread until `*done` or roughly `ms` passes without it; returns `*done`. */
static bool pump(const bool *done, int ms)
{
	int waited = 0;
	while (!*done && waited < ms) {
		loop_lock();
		node *item = loop_pop();
		if (!item) {
			loop_wait(10);
			waited += 10;
			item = loop_pop();
		}
		loop_unlock();
		if (item) {
			moq_work_run(item->work);
			free(item);
		}
	}
	return *done;
}

/* Each async result lands in one of these, on this thread. */
typedef struct {
	bool done;
	moq_error *error;
	void *value;
} result;

static void on_value(void *user_data, moq_error *error, void *value)
{
	result *out = user_data;
	out->done = true;
	out->error = error;
	out->value = value;
}

static void on_server(void *user_data, moq_error *error, moq_server *value)
{
	on_value(user_data, error, value);
}

static void on_request(void *user_data, moq_error *error, moq_request *value)
{
	on_value(user_data, error, value);
}

static void on_session(void *user_data, moq_error *error, moq_session *value)
{
	on_value(user_data, error, value);
}

static void on_broadcast(void *user_data, moq_error *error, moq_broadcast_consumer *value)
{
	on_value(user_data, error, value);
}

static void on_audio(void *user_data, moq_error *error, moq_audio_consumer *value)
{
	on_value(user_data, error, value);
}

static void on_encoder(void *user_data, moq_error *error, moq_video_encoder *value)
{
	on_value(user_data, error, value);
}

static void on_catalog_consumer(void *user_data, moq_error *error, moq_media_catalog_consumer *value)
{
	on_value(user_data, error, value);
}

static void on_catalog(void *user_data, moq_error *error, moq_catalog *value)
{
	on_value(user_data, error, value);
}

static void on_track(void *user_data, moq_error *error, moq_ordered_track_consumer *value)
{
	on_value(user_data, error, value);
}

static void on_frame(void *user_data, moq_error *error, moq_frame *value)
{
	on_value(user_data, error, value);
}

/* Set once moq_shutdown returns, after which no callback may run. */
static bool shut_down = false;

static void on_late(void *user_data, moq_error *error, moq_frame *value)
{
	CHECK(!shut_down);
	on_value(user_data, error, value);
}

/* Waits for a result the probe expects to succeed and returns its value. */
static void *await(result *pending, const char *what)
{
	if (!pump(&pending->done, 5000)) {
		fprintf(stderr, "%s timed out\n", what);
		abort();
	}
	ok(pending->error, what);
	return pending->value;
}

static void on_announce(void *user_data, moq_error *error, moq_announce_event *value)
{
	on_value(user_data, error, value);
}

static void on_token_status(void *user_data, moq_error *error, moq_token_status *value)
{
	on_value(user_data, error, value);
}

static void on_video_producer(void *user_data, moq_error *error, moq_video_producer *value)
{
	on_value(user_data, error, value);
}

static void on_video_consumer(void *user_data, moq_error *error, moq_video_consumer *value)
{
	on_value(user_data, error, value);
}

static void on_video_read(void *user_data, moq_error *error, moq_video_read *value)
{
	on_value(user_data, error, value);
}

static void on_done(void *user_data, moq_error *error)
{
	on_value(user_data, error, NULL);
}

/* Pass a borrowed color and an optional preset, then free both owned reports. */
static void video_settings(void)
{
	moq_video_color color = {MOQ_VIDEO_MATRIX_BT709, MOQ_VIDEO_RANGE_FULL, MOQ_VIDEO_PRIMARIES_BT709,
				 MOQ_VIDEO_TRANSFER_BT709};
	moq_video_encoder_input input = moq_video_encoder_input_default();
	CHECK(!input.color);
	input.format = moq_video_pixel_format_i420();
	input.width = 64;
	input.height = 48;
	input.framerate = (moq_video_frame_rate){30, 1};
	input.color = &color;
	moq_video_backend backend = {.tag = MOQ_VIDEO_BACKEND_SOFTWARE};
	moq_video_encoder_output output = moq_video_encoder_output_default();
	CHECK(!output.preset.has_value);
	output.codec = moq_video_codec_h264();
	output.backend = &backend;
	output.preset = (moq_optional_video_preset){true, MOQ_VIDEO_PRESET_QUALITY};
	result opened = {0};
	moq_task *task = moq_video_encoder_open(&input, &output, on_encoder, &opened);
	moq_video_encoder *encoder = await(&opened, "open video encoder");
	moq_task_free(task);
	moq_video_pixel_format_free(input.format);
	moq_video_codec_free(output.codec);

	char *name = NULL;
	ok(moq_video_encoder_name(encoder, &name), "encoder backend");
	CHECK(strcmp(name, "openh264") == 0);
	moq_string_free(name);
	moq_video_applied *applied = NULL;
	ok(moq_video_encoder_applied(encoder, &applied), "applied video settings");
	moq_video_encoder_free(encoder);
	CHECK(applied->preset.has_value && applied->preset.value == MOQ_VIDEO_PRESET_BALANCED);
	CHECK(applied->controls[0] && applied->cut && applied->frame_drops == MOQ_VIDEO_FRAME_DROPS_ALLOWED);
	moq_video_applied_free(applied);
}

/* The default acceptor grants SETUP but refuses extra credentials. */
static moq_token_watch *check_tokens(moq_session *session)
{
	moq_tokens *tokens = moq_session_tokens(session);
	CHECK(tokens);
	moq_token_watch *setup = NULL;
	moq_error *error = moq_tokens_watch(tokens, "", &setup);
	CHECK(error && error->tag == MOQ_ERROR_CONFIG);
	moq_error_free(error);
	ok(moq_tokens_watch(tokens, "setup", &setup), "watch setup");
	moq_token_watch *extra = NULL;
	ok(moq_tokens_watch(tokens, "extra", &extra), "watch extra");
	moq_token_watch *late = NULL;
	ok(moq_tokens_watch(tokens, "extra", &late), "watch late");
	moq_token_status *status = moq_token_watch_status(extra);
	CHECK(status->verdict.tag == MOQ_TOKEN_VERDICT_PENDING && !status->grant);
	moq_token_status_free(status);

	const char *items[] = {"setup", "extra"};
	moq_string_list both = {items, 2};
	ok(moq_tokens_set(tokens, &both), "set tokens");
	result changed = {0};
	moq_task *task = moq_token_watch_changed(extra, on_token_status, &changed);
	status = await(&changed, "extra verdict");
	CHECK(status->verdict.tag == MOQ_TOKEN_VERDICT_REFUSED && !status->grant);
	CHECK(status->verdict.refused.error.tag == MOQ_ERROR_UNSUPPORTED);
	moq_token_status_free(status);
	moq_task_free(task);

	result delayed = {0};
	task = moq_token_watch_changed(late, on_token_status, &delayed);
	status = await(&delayed, "late verdict");
	CHECK(status->verdict.tag == MOQ_TOKEN_VERDICT_REFUSED && !status->grant);
	moq_token_status_free(status);
	moq_task_free(task);

	moq_token_watch_cancel(setup);
	result cancelled = {0};
	task = moq_token_watch_changed(setup, on_token_status, &cancelled);
	CHECK(pump(&cancelled.done, 5000));
	CHECK(cancelled.error && cancelled.error->tag == MOQ_ERROR_CANCELLED);
	moq_error_free(cancelled.error);
	moq_task_free(task);
	status = moq_token_watch_status(setup);
	CHECK(status->verdict.tag == MOQ_TOKEN_VERDICT_GRANTED && status->grant);
	moq_token_status_free(status);
	moq_token_watch_free(setup);
	moq_token_watch_free(extra);
	moq_tokens_free(tokens);
	return late;
}

/* Over moq-lite-06, whose wire carries no identity, the session mints the announced one.
 * Passed back as is, it pins request and follow; its text, parsed, names another identity. */
static void minted_identity(void)
{
	moq_identity *empty = NULL;
	moq_error *error = moq_identity_parse("", &empty);
	CHECK(error && error->tag == MOQ_ERROR_INVALID_IDENTITY && !empty);
	moq_error_free(error);

	moq_origin_config origin_config = moq_origin_config_default();
	moq_origin_producer *origin = moq_origin_producer_new(&origin_config);
	moq_route_options route_options = moq_route_options_default();
	moq_route *route = NULL;
	ok(moq_origin_producer_route(origin, "live", &route_options, &route), "minted route");

	const char *generate[] = {"localhost"};
	const char *versions[] = {"moq-lite-06"};
	moq_server_config server_config = moq_server_config_default();
	server_config.bind = "127.0.0.1:0";
	server_config.versions.data = versions;
	server_config.versions.len = 1;
	server_config.tls.tag = MOQ_SERVER_TLS_GENERATE;
	server_config.tls.generate.hostnames.data = generate;
	server_config.tls.generate.hostnames.len = 1;
	server_config.origins.tag = MOQ_SESSION_ORIGINS_SEPARATE;
	server_config.origins.separate.publish = origin;
	result listening = {0};
	moq_task *task = moq_server_listen(&server_config, on_server, &listening);
	moq_server *server = await(&listening, "lite-06 listen");
	moq_task_free(task);
	char *addr = moq_server_local_addr(server);

	moq_client_config client_config = moq_client_config_default();
	CHECK(client_config.mode.tag == MOQ_RECONNECT_MODE_REDIAL);
	CHECK(client_config.tls.trust.tag == MOQ_CLIENT_TRUST_SYSTEM);
	CHECK(client_config.websocket.tag == MOQ_WEB_SOCKET_CONFIG_ENABLED);
	CHECK(client_config.mode.redial.goaway.redirect == MOQ_REDIRECT_SAME_HOST);
	client_config.tls.trust.tag = MOQ_CLIENT_TRUST_INSECURE;
	client_config.versions = server_config.versions;
	client_config.implementation = MOQ_IMPLEMENTATION;
	moq_client *client = NULL;
	ok(moq_client_new(&client_config, &client), "lite-06 client new");
	char url[128];
	snprintf(url, sizeof(url), "https://%s", addr);
	moq_string_free(addr);
	result accepting = {0};
	result connecting = {0};
	moq_task *accept_task = moq_server_accept(server, on_request, &accepting);
	moq_task *connect_task = moq_client_connect(client, url, on_session, &connecting);
	moq_request *request = await(&accepting, "lite-06 accept");
	CHECK(request);
	result serving = {0};
	moq_session_origins request_origins = {0};
	request_origins.tag = MOQ_SESSION_ORIGINS_SEPARATE;
	moq_task *serve_task = moq_request_accept(request, &request_origins, on_session, &serving);
	moq_session *served = await(&serving, "lite-06 request accept");
	moq_session *session = await(&connecting, "lite-06 connect");
	moq_task_free(accept_task);
	moq_task_free(connect_task);
	moq_task_free(serve_task);
	moq_optional_transport client_transport = moq_session_transport(session);
	CHECK(client_transport.has_value && client_transport.value == MOQ_TRANSPORT_WEB_TRANSPORT);
	moq_optional_transport server_transport = moq_session_transport(served);
	CHECK(server_transport.has_value && server_transport.value == MOQ_TRANSPORT_WEB_TRANSPORT);

	moq_origin_consumer *consumer = moq_session_consume(session);
	moq_announce_config announce_config = moq_announce_config_default();
	moq_announce_consumer *announced = NULL;
	ok(moq_origin_consumer_announced(consumer, &announce_config, &announced), "announced");
	result next = {0};
	task = moq_announce_consumer_next(announced, on_announce, &next);
	moq_announce_event *event = await(&next, "announce event");
	moq_task_free(task);
	CHECK(event && event->tag == MOQ_ANNOUNCE_EVENT_PRESENT);
	moq_identity *minted = event->present.announce.route.identity;
	CHECK(moq_identity_is_minted(minted));

	result requested = {0};
	task = moq_origin_consumer_request(consumer, "live", minted, on_broadcast, &requested);
	moq_broadcast_consumer_free(await(&requested, "request the minted identity"));
	moq_task_free(task);
	moq_following *following = NULL;
	ok(moq_origin_consumer_follow(consumer, "live", minted, &following), "follow the minted identity");
	result available = {0};
	task = moq_following_available(following, on_broadcast, &available);
	moq_broadcast_consumer *followed = await(&available, "available the minted identity");
	CHECK(followed);
	moq_broadcast_consumer_free(followed);
	moq_task_free(task);

	/* A handle's == compares pointers, so moq_identity_eq compares identities. */
	char *text = moq_identity_text(minted);
	moq_identity *named = NULL;
	ok(moq_identity_parse(text, &named), "parse the minted text");
	moq_string_free(text);
	CHECK(!moq_identity_is_minted(named));
	CHECK(!moq_identity_eq(named, minted) && moq_identity_ne(named, minted));
	CHECK(moq_identity_eq(minted, minted));
	result refused = {0};
	task = moq_origin_consumer_request(consumer, "live", named, on_broadcast, &refused);
	CHECK(pump(&refused.done, 5000));
	CHECK(refused.error && refused.error->tag == MOQ_ERROR_PROTOCOL && !refused.value);
	moq_error_free(refused.error);
	moq_task_free(task);
	moq_identity_free(named);
	moq_announce_event_free(event);

	moq_following_cancel(following);
	moq_announce_consumer_cancel(announced);
	moq_session_cancel(session, 0);
	moq_session_cancel(served, 0);
	moq_server_cancel(server);
	moq_route_cancel(route);
	moq_following_free(following);
	moq_announce_consumer_free(announced);
	moq_origin_consumer_free(consumer);
	moq_session_free(session);
	moq_session_free(served);
	moq_request_free(request);
	moq_client_free(client);
	moq_server_free(server);
	moq_route_free(route);
	moq_origin_producer_free(origin);
}

/* Late viewers can find a finished track until live media passes the catalog cutoff. */
static void finished_media(void)
{
	moq_broadcast_producer *broadcast = NULL;
	ok(moq_broadcast_producer_new(&broadcast), "history broadcast");
	const uint8_t head[] = {'O', 'p', 'u', 's', 'H', 'e', 'a', 'd', 1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0};
	const uint8_t packet[] = {8, 0, 0};
	moq_audio_init init = {.format = moq_audio_format_opus(), .data = {head, sizeof(head)}};
	moq_media_target target = {.tag = MOQ_MEDIA_TARGET_NAMED};
	target.named.name = "first";
	moq_media_track_producer *audio = NULL;
	ok(moq_media_track_producer_audio(broadcast, &target, &init, &audio), "first audio");
	moq_frame frame = {.payload = {packet, sizeof(packet)},
			   .timestamp = {.scale = {.has_value = true, .value = 1000}}};
	ok(moq_media_track_producer_write_frame(audio, &frame), "first packet");
	ok(moq_media_track_producer_finish(audio, &(moq_timestamp){.value = 20000,
								   .scale = {.has_value = true, .value = 1000000}}),
	   "finish first audio");
	moq_media_track_producer_free(audio);
	audio = NULL;
	moq_error *error = moq_media_track_producer_audio(broadcast, &target, &init, &audio);
	CHECK(error && error->tag == MOQ_ERROR_DUPLICATE && !audio);
	moq_error_free(error);

	target.named.name = "later";
	frame.timestamp.value = 31000;
	ok(moq_media_track_producer_audio(broadcast, &target, &init, &audio), "later audio");
	ok(moq_media_track_producer_write_frame(audio, &frame), "later packet");
	ok(moq_media_track_producer_finish(audio, NULL), "finish later audio");
	moq_media_track_producer_free(audio);
	target.named.name = "first";
	ok(moq_media_track_producer_audio(broadcast, &target, &init, &audio), "name released at eviction");
	moq_media_track_producer_free(audio);
	moq_audio_format_free(init.format);
	ok(moq_broadcast_producer_close(broadcast), "close history broadcast");
	moq_broadcast_producer_free(broadcast);
}

static moq_timestamp milliseconds(uint64_t value)
{
	return (moq_timestamp){.value = value, .scale = {.has_value = true, .value = 1000}};
}

/* Whether the catalog lists video `name`, and the exclusive end it declares. */
static bool video_end(moq_broadcast_producer *broadcast, const char *name, moq_optional_u64 *end)
{
	moq_broadcast_consumer *consumer = NULL;
	ok(moq_broadcast_producer_consume(broadcast, &consumer), "consume for the catalog");
	result subscribed = {0};
	moq_task *task = moq_media_catalog_consumer_subscribe(consumer, 0, on_catalog_consumer, &subscribed);
	moq_media_catalog_consumer *reader = await(&subscribed, "subscribe catalog");
	moq_task_free(task);
	result next = {0};
	task = moq_media_catalog_consumer_next(reader, on_catalog, &next);
	moq_catalog *catalog = await(&next, "read catalog");
	moq_task_free(task);
	bool listed = false;
	for (size_t i = 0; i < catalog->video.len; i++) {
		if (strcmp(catalog->video.keys[i], name) == 0) {
			listed = true;
			*end = catalog->video.values[i].end;
		}
	}
	moq_catalog_free(catalog);
	moq_media_catalog_consumer_free(reader);
	moq_broadcast_consumer_free(consumer);
	return listed;
}

/* Publish encoded video `name` with one keyframe at `at`. */
static moq_media_track_producer *encoded_video(moq_broadcast_producer *broadcast, const char *name, moq_timestamp at)
{
	static const uint8_t keyframe[] = {0,    0,    0,    1,    0x67, 0x64, 0,    0x1f, 0xac, 0x24, 0x84, 1,
					   0x40, 0x16, 0xec, 4,    0x40, 0,    0,    3,    0,    0x40, 0,    0,
					   0x0c, 0x23, 0xc6, 0x0c, 0x92, 0,    0,    0,    1,    0x68, 0xee, 0x32,
					   0xc8, 0xb0, 0,    0,    0,    1,    0x65, 0x88, 0x84, 0x21};
	moq_video_init init = {.format = moq_video_format_h264()};
	moq_media_target target = {.tag = MOQ_MEDIA_TARGET_NAMED};
	target.named.name = name;
	moq_media_track_producer *video = NULL;
	ok(moq_media_track_producer_video(broadcast, &target, &init, &video), "encoded video");
	moq_video_format_free(init.format);
	moq_frame frame = {.payload = {keyframe, sizeof(keyframe)}, .timestamp = at};
	ok(moq_media_track_producer_write_frame(video, &frame), "keyframe");
	return video;
}

/* A video consumer reports its estimated playout delay before and after a decoded frame. */
static void video_delay(void)
{
	moq_broadcast_producer *broadcast = NULL;
	moq_media_catalog_producer *catalog = NULL;
	ok(moq_broadcast_producer_new(&broadcast), "video delay broadcast");
	ok(moq_media_catalog_producer_new(broadcast, &catalog), "video delay catalog");
	moq_video_producer_options options = moq_video_producer_options_default();
	options.input.format = moq_video_pixel_format_rgba();
	options.input.width = 64;
	options.input.height = 48;
	options.input.framerate = (moq_video_frame_rate){30, 1};
	options.output.codec = moq_video_codec_h264();
	moq_video_backend backend = {.tag = MOQ_VIDEO_BACKEND_SOFTWARE};
	options.output.backend = &backend;
	options.track = "delay";
	result opened = {0};
	moq_task *task = moq_video_producer_open(catalog, &options, on_video_producer, &opened);
	moq_video_producer *producer = await(&opened, "open video delay producer");
	moq_task_free(task);

	moq_broadcast_consumer *source = NULL;
	ok(moq_broadcast_producer_consume(broadcast, &source), "consume video delay broadcast");
	result subscribed = {0};
	task = moq_media_catalog_consumer_subscribe(source, 0, on_catalog_consumer, &subscribed);
	moq_media_catalog_consumer *catalog_reader = await(&subscribed, "subscribe video delay catalog");
	moq_task_free(task);
	result next = {0};
	task = moq_media_catalog_consumer_next(catalog_reader, on_catalog, &next);
	moq_catalog *snapshot = await(&next, "read video delay catalog");
	moq_task_free(task);
	CHECK(snapshot->video.len == 1);

	moq_video_track_config config = moq_video_track_config_default();
	config.id = snapshot->video.keys[0];
	config.rendition = snapshot->video.values[0];
	config.output.backend = &backend;
	CHECK(config.output.estimate);
	result decoded = {0};
	task = moq_video_consumer_subscribe(source, &config, on_video_consumer, &decoded);
	moq_video_consumer *consumer = await(&decoded, "subscribe video delay consumer");
	moq_task_free(task);
	CHECK(moq_video_consumer_delay(consumer) > 0);

	uint8_t pixels[64 * 48 * 4] = {0x80};
	moq_video_frame frame = {.timestamp = milliseconds(0), .data = {pixels, sizeof pixels}};
	result written = {0};
	task = moq_video_producer_write(producer, &frame, on_done, &written);
	CHECK(pump(&written.done, 5000));
	ok(written.error, "write video delay frame");
	moq_task_free(task);
	result read = {0};
	task = moq_video_consumer_next(consumer, on_video_read, &read);
	moq_video_read *value = await(&read, "read video delay frame");
	moq_task_free(task);
	CHECK(value);
	moq_video_read_free(value);
	CHECK(moq_video_consumer_delay(consumer) > 0);

	moq_video_consumer_cancel(consumer);
	moq_video_consumer_free(consumer);
	moq_video_producer_free(producer);
	moq_video_pixel_format_free(options.input.format);
	moq_video_codec_free(options.output.codec);
	moq_catalog_free(snapshot);
	moq_media_catalog_consumer_free(catalog_reader);
	moq_broadcast_consumer_free(source);
	moq_media_catalog_producer_free(catalog);
	ok(moq_broadcast_producer_close(broadcast), "close video delay broadcast");
	moq_broadcast_producer_free(broadcast);
}

/* Video states no frame durations, so its track has an end only when the caller names one. */
static void finished_video(void)
{
	moq_broadcast_producer *broadcast = NULL;
	ok(moq_broadcast_producer_new(&broadcast), "video history broadcast");
	moq_optional_u64 listed = {0};
	const moq_timestamp start = milliseconds(0), end = milliseconds(40);

	moq_media_track_producer *video = encoded_video(broadcast, "known", start);
	ok(moq_media_track_producer_finish(video, &end), "finish at an end");
	CHECK(video_end(broadcast, "known", &listed) && listed.has_value && listed.value == 40);
	moq_error *error = moq_media_track_producer_finish(video, &end);
	CHECK(error && error->tag == MOQ_ERROR_CLOSED);
	moq_error_free(error);
	moq_media_track_producer_free(video);

	video = encoded_video(broadcast, "cut", start);
	ok(moq_media_track_producer_cut(video, &end), "cut at an end");
	ok(moq_media_track_producer_finish(video, NULL), "finish at the cut");
	CHECK(video_end(broadcast, "cut", &listed) && listed.has_value && listed.value == 40);
	moq_media_track_producer_free(video);

	video = encoded_video(broadcast, "unknown", start);
	ok(moq_media_track_producer_finish(video, NULL), "finish without an end");
	CHECK(video_end(broadcast, "unknown", &listed) && !listed.has_value);
	moq_media_track_producer_free(video);

	/* An end the last frame reaches drops the track. */
	video = encoded_video(broadcast, "refused", end);
	error = moq_media_track_producer_finish(video, &end);
	CHECK(error && error->tag == MOQ_ERROR_INVALID);
	moq_error_free(error);
	CHECK(!video_end(broadcast, "refused", &listed));
	moq_media_track_producer_free(video);

	/* Media past the age cutoff evicts the track with an end, and not the one without. */
	const moq_timestamp later = milliseconds(31040);
	video = encoded_video(broadcast, "later", milliseconds(31000));
	ok(moq_media_track_producer_finish(video, &later), "finish later video");
	moq_media_track_producer_free(video);
	CHECK(!video_end(broadcast, "known", &listed));
	CHECK(video_end(broadcast, "unknown", &listed) && !listed.has_value);

	/* A raw track nobody watched published nothing, so with an end it leaves at once. */
	moq_media_catalog_producer *catalog = NULL;
	ok(moq_media_catalog_producer_new(broadcast, &catalog), "video catalog");
	moq_video_backend backend = {.tag = MOQ_VIDEO_BACKEND_SOFTWARE};
	moq_video_producer_options options = {.input = moq_video_encoder_input_default(),
					      .output = moq_video_encoder_output_default(),
					      .track = "raw"};
	options.input.format = moq_video_pixel_format_i420();
	options.input.width = 64;
	options.input.height = 48;
	options.input.framerate = (moq_video_frame_rate){25, 1};
	options.output.codec = moq_video_codec_h264();
	options.output.backend = &backend;
	for (int with_end = 1; with_end >= 0; with_end--) {
		result opened = {0};
		moq_task *task = moq_video_producer_open(catalog, &options, on_video_producer, &opened);
		moq_video_producer *raw = await(&opened, "open raw video");
		moq_task_free(task);
		CHECK(video_end(broadcast, "raw", &listed) && !listed.has_value);
		result finished = {0};
		task = moq_video_producer_finish(raw, with_end ? &end : NULL, on_done, &finished);
		CHECK(pump(&finished.done, 5000));
		ok(finished.error, "finish raw video");
		moq_task_free(task);
		CHECK(video_end(broadcast, "raw", &listed) == !with_end);
		moq_video_producer_free(raw);
	}
	moq_video_pixel_format_free(options.input.format);
	moq_video_codec_free(options.output.codec);
	moq_media_catalog_producer_free(catalog);
	ok(moq_broadcast_producer_close(broadcast), "close video history broadcast");
	moq_broadcast_producer_free(broadcast);
}

/* A catalog carries the media clock and JSON tracks separately from writable extensions. */
static void catalog_sections(moq_broadcast_producer *broadcast, moq_broadcast_consumer *remote)
{
	const uint8_t aac_lc_stereo[] = {0x12, 0x10};
	moq_audio_init init = {.format = moq_audio_format_aac(), .data = {aac_lc_stereo, sizeof(aac_lc_stereo)}};
	moq_media_target target = {.tag = MOQ_MEDIA_TARGET_NAMED};
	moq_media_track_producer *audio = NULL;
	ok(moq_media_track_producer_audio(broadcast, &target, &init, &audio), "AAC producer");
	moq_audio_format_free(init.format);
	moq_track_info info = moq_track_info_default();
	info.timescale.has_value = true;
	info.timescale.value = 1000;
	moq_track_producer *track = NULL;
	ok(moq_broadcast_producer_publish_track(broadcast, "events", &info, &track), "events track");
	moq_json_stream_producer *events = NULL;
	ok(moq_json_stream_producer_new(broadcast, track, &events), "events producer");
	moq_track_producer_free(track);
	moq_media_catalog_producer *writer = NULL;
	ok(moq_media_catalog_producer_new(broadcast, &writer), "catalog producer");
	ok(moq_media_catalog_producer_set_section(writer, "app", "42"), "application section");

	result subscribed = {0};
	moq_task *task = moq_media_catalog_consumer_subscribe(remote, 0, on_catalog_consumer, &subscribed);
	moq_media_catalog_consumer *reader = await(&subscribed, "subscribe catalog");
	moq_task_free(task);
	result next = {0};
	task = moq_media_catalog_consumer_next(reader, on_catalog, &next);
	moq_catalog *catalog = await(&next, "read catalog");
	moq_task_free(task);
	CHECK(catalog && catalog->audio.len == 1);
	moq_string_string_map standard = catalog->standard_sections;
	const char *json = NULL, *sync = NULL;
	for (size_t i = 0; i < standard.len; i++) {
		if (strcmp(standard.keys[i], "json") == 0) {
			json = standard.values[i];
		} else if (strcmp(standard.keys[i], "sync") == 0) {
			sync = standard.values[i];
		}
	}
	CHECK(standard.len == 2 && json && sync);
	CHECK(strcmp(json, "{\"tracks\":{\"events\":{\"mode\":\"stream\"}}}") == 0);
	CHECK(strstr(sync, "\"clock\""));
	moq_string_string_map app = catalog->sections;
	CHECK(app.len == 1 && strcmp(app.keys[0], "app") == 0 && strcmp(app.values[0], "42") == 0);
	ok(moq_media_catalog_producer_set_section(writer, app.keys[0], app.values[0]), "republish application section");

	moq_catalog_free(catalog);
	moq_media_catalog_consumer_free(reader);
	moq_media_catalog_producer_free(writer);
	moq_json_stream_producer_free(events);
	moq_media_track_producer_free(audio);
}

/* Negative controls for `just c sanitize`: each mode commits one fault that one sanitizer reports,
 * and exits 0 if none does, so a lane that stopped instrumenting fails instead of passing. */
static int fault(int argc, const char *mode)
{
	if (strcmp(mode, "leak") == 0) {
		/* A handle the caller never frees. */
		moq_origin_config config = moq_origin_config_default();
		moq_origin_producer *volatile leaked = moq_origin_producer_new(&config);
		leaked = NULL;
		(void)leaked;
		return 0;
	}
	if (strcmp(mode, "overflow") == 0) {
		char *volatile buffer = malloc(8);
		/* argc (2) keeps the index, one past the end, opaque to the compiler. */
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
	fprintf(stderr, "unknown fault: %s\n", mode);
	return 2;
}

int main(int argc, char **argv)
{
	if (argc > 1) {
		return fault(argc, argv[1]);
	}
#ifdef _WIN32
	InitializeSRWLock(&loop.lock);
	InitializeConditionVariable(&loop.ready);
#else
	pthread_mutex_init(&loop.lock, NULL);
	pthread_cond_init(&loop.ready, NULL);
#endif
	moq_dispatcher dispatcher = {loop_dispatch, loop_shutdown, NULL};
	moq_set_dispatcher(&dispatcher);

	/* Only the defaults carry moq-net's zero max delay, with no min; a bare record leaves both unset. */
	moq_subscription *defaults = moq_subscription_defaults();
	CHECK(!defaults->delay.min.has_value);
	CHECK(defaults->delay.max.has_value && defaults->delay.max.value == 0);
	moq_subscription_free(defaults);
	moq_subscription bare = moq_subscription_default();
	CHECK(!bare.delay.max.has_value);

	finished_media();
	finished_video();
	video_settings();
	video_delay();
	minted_identity();

	/* Publisher: a server whose origin serves one broadcast with one track. */
	moq_origin_config origin_config = moq_origin_config_default();
	moq_origin_producer *origin = moq_origin_producer_new(&origin_config);
	/* Hidden until its track exists. */
	moq_route_options route_options = moq_route_options_default();
	route_options.hidden = true;
	moq_identity *camera = NULL;
	ok(moq_identity_parse("camera", &camera), "parse camera identity");
	moq_stable_identity stable = {.id = camera, .epoch = 1};
	route_options.identity = &stable;
	moq_route *route = NULL;
	ok(moq_origin_producer_route(origin, "probe", &route_options, &route), "route");
	moq_broadcast_producer *broadcast = moq_route_broadcast(route);
	moq_identity *identity = moq_route_identity(route);
	CHECK(identity && moq_identity_eq(identity, camera));
	moq_identity_free(camera);
	moq_identity_free(identity);
	moq_track_info info = moq_track_info_default();
	info.timescale.has_value = true;
	info.timescale.value = 1000000;
	moq_track_producer *track = NULL;
	ok(moq_broadcast_producer_publish_track(broadcast, "data", &info, &track), "publish_track");
	moq_track_producer *taken = NULL;
	moq_error *error = NULL;
	error = moq_broadcast_producer_publish_track(broadcast, "data", &info, &taken);
	CHECK(error && error->tag == MOQ_ERROR_DUPLICATE && !taken);
	moq_error_free(error);
	ok(moq_route_announce(route), "announce");

	const char *generate[] = {"localhost"};
	const char *versions[] = {"moq-lite-07"};
	moq_server_config server_config = moq_server_config_default();
	server_config.bind = "127.0.0.1:0";
	server_config.versions.data = versions;
	server_config.versions.len = 1;
	server_config.tls.tag = MOQ_SERVER_TLS_GENERATE;
	server_config.tls.generate.hostnames.data = generate;
	server_config.tls.generate.hostnames.len = 1;
	server_config.origins.tag = MOQ_SESSION_ORIGINS_SEPARATE;
	server_config.origins.separate.publish = origin;
	result listening = {0};
	moq_task *task = moq_server_listen(&server_config, on_server, &listening);
	moq_server *server = await(&listening, "listen");
	moq_task_free(task);
	char *addr = moq_server_local_addr(server);

	/* Both halves of the handshake are pending at once, and complete on this thread. */
	moq_client_config client_config = moq_client_config_default();
	client_config.tls.trust.tag = MOQ_CLIENT_TRUST_INSECURE;
	client_config.versions = server_config.versions;
	const char *credentials[] = {"setup"};
	client_config.tokens.data = credentials;
	client_config.tokens.len = 1;
	client_config.implementation = MOQ_IMPLEMENTATION;
	moq_client *client = NULL;
	ok(moq_client_new(&client_config, &client), "client new");
	char url[128];
	snprintf(url, sizeof(url), "https://%s", addr);
	moq_string_free(addr);
	result accepting = {0};
	result connecting = {0};
	moq_task *accept_task = moq_server_accept(server, on_request, &accepting);
	moq_task *connect_task = moq_client_connect(client, url, on_session, &connecting);
	moq_request *request = await(&accepting, "accept");
	CHECK(request);
	/* The package names itself ahead of moq-ffi, so a server can tell bindings apart. */
	char *implementation = moq_request_peer_implementation(request);
	CHECK(implementation && strncmp(implementation, "moq-c/", 6) == 0);
	moq_string_free(implementation);
	result serving = {0};
	moq_session_origins request_origins = {0};
	request_origins.tag = MOQ_SESSION_ORIGINS_SEPARATE;
	moq_task *serve_task = moq_request_accept(request, &request_origins, on_session, &serving);
	moq_session *served = await(&serving, "request accept");
	moq_session *session = await(&connecting, "connect");
	moq_task_free(accept_task);
	moq_task_free(connect_task);
	moq_task_free(serve_task);
	moq_token_watch *late_watch = check_tokens(session);

	/* Subscriber: resolve the announced broadcast and subscribe to its track. */
	moq_origin_consumer *remote_origin = moq_session_consume(session);
	moq_following *following = NULL;
	ok(moq_origin_consumer_follow(remote_origin, "probe", NULL, &following), "follow");
	result available = {0};
	task = moq_following_available(following, on_broadcast, &available);
	moq_broadcast_consumer *remote = await(&available, "available");
	moq_task_free(task);
	catalog_sections(broadcast, remote);
	/* An Opus decoder opens at 48 kHz even when the catalog lists another rate. */
	moq_track_producer *mic = NULL;
	ok(moq_broadcast_producer_publish_track(broadcast, "mic", &info, &mic), "publish mic");
	moq_audio_track_config config = {.id = "mic",
					 .rendition = moq_audio_default(),
					 .output = moq_audio_decoder_output_default()};
	config.rendition.codec = "opus";
	config.rendition.sample_rate = 32000;
	config.rendition.channel_count = 1;
	config.rendition.container.tag = MOQ_CONTAINER_LEGACY;
	config.output.format = moq_audio_sample_format_f32();
	result decoded = {0};
	task = moq_audio_consumer_subscribe(remote, &config, on_audio, &decoded);
	moq_audio_consumer *audio = await(&decoded, "subscribe audio");
	moq_task_free(task);
	CHECK(moq_audio_consumer_sample_rate(audio) == 48000);
	CHECK(moq_audio_consumer_channels(audio) == 1);
	moq_audio_consumer_free(audio);
	moq_audio_sample_format_free(config.output.format);
	moq_track_producer_free(mic);

	result subscribed = {0};
	task = moq_broadcast_consumer_subscribe_track_ordered(remote, "data", NULL, on_track, &subscribed);
	moq_ordered_track_consumer *consumer = await(&subscribed, "subscribe_track_ordered");
	moq_task_free(task);

	/* Freeing a pending task cancels the read, and its callback never runs, even while the
	 * next read below pumps the loop. */
	result cancelled = {0};
	task = moq_ordered_track_consumer_read_frame(consumer, on_frame, &cancelled);
	moq_task_free(task);

	/* The consumer survives the cancelled read and delivers the next frame. */
	result reading = {0};
	task = moq_ordered_track_consumer_read_frame(consumer, on_frame, &reading);
	const uint8_t hello[] = {'h', 'e', 'l', 'l', 'o'};
	moq_frame frame = {
		.payload = {.data = hello, .len = sizeof(hello)},
		.timestamp = {.value = 1000, .scale = {.has_value = true, .value = 1000000}},
	};
	ok(moq_track_producer_write_frame(track, &frame), "write_frame");
	moq_frame *received = await(&reading, "read_frame");
	moq_task_free(task);
	CHECK(received);
	CHECK(received->payload.len == sizeof(hello));
	CHECK(memcmp(received->payload.data, hello, sizeof(hello)) == 0);
	/* Lite-07 carries both the Implementation parameter and frame timestamps, at any scale. */
	CHECK(received->timestamp.scale.has_value &&
	      received->timestamp.value * 1000000 == 1000 * received->timestamp.scale.value);
	moq_frame_free(received);
	CHECK(!cancelled.done);

	/* Reading past a finished track delivers no frame. */
	ok(moq_track_producer_finish(track), "track finish");
	result ended = {0};
	task = moq_ordered_track_consumer_read_frame(consumer, on_frame, &ended);
	CHECK(await(&ended, "read_frame at end") == NULL);
	moq_task_free(task);

	/* An async error arrives through the callback as a value too. */
	moq_client *closed = NULL;
	ok(moq_client_new(&client_config, &closed), "client new");
	moq_client_cancel(closed);
	result refused = {0};
	task = moq_client_connect(closed, url, on_session, &refused);
	CHECK(pump(&refused.done, 5000));
	CHECK(refused.error && refused.error->tag == MOQ_ERROR_CANCELLED);
	moq_error_free(refused.error);
	moq_task_free(task);
	moq_client_free(closed);

	ok(moq_broadcast_producer_close(broadcast), "broadcast close");
	result shutdown = {0};
	task = moq_token_watch_changed(late_watch, on_token_status, &shutdown);
	moq_session_cancel(session, 0);
	CHECK(pump(&shutdown.done, 5000));
	CHECK(shutdown.error && shutdown.error->tag == MOQ_ERROR_CLOSED);
	moq_error_free(shutdown.error);
	moq_task_free(task);
	moq_token_watch_free(late_watch);
	moq_session_cancel(served, 0);
	moq_server_cancel(server);

	moq_ordered_track_consumer_free(consumer);
	moq_broadcast_consumer_free(remote);
	moq_following_free(following);
	moq_origin_consumer_free(remote_origin);
	moq_session_free(session);
	moq_session_free(served);
	moq_request_free(request);
	moq_client_free(client);
	moq_server_free(server);
	moq_track_producer_free(track);
	moq_broadcast_producer_free(broadcast);
	moq_route_free(route);
	moq_origin_producer_free(origin);

	/* A first dial that fails ends the connect with its error rather than retrying; the server
     * is gone, so the dial fails. */
	moq_client_config retry_config = moq_client_config_default();
	retry_config.timeout.tag = MOQ_BOUND_DURATION;
	retry_config.timeout.duration.value = 100000000; /* 100ms */
	retry_config.websocket.tag = MOQ_WEB_SOCKET_CONFIG_DISABLED;
	moq_client *retrying = NULL;
	ok(moq_client_new(&retry_config, &retrying), "client new");
	result dialing = {0};
	task = moq_client_connect(retrying, url, on_session, &dialing);
	if (!pump(&dialing.done, 5000)) {
		fprintf(stderr, "failing connect timed out\n");
		abort();
	}
	moq_task_free(task);
	CHECK(dialing.error);
	CHECK(dialing.error->tag == MOQ_ERROR_CONNECT);
	moq_error_free(dialing.error);

	/* No transport dials this scheme, so the error says not to dial again. */
	result undialable = {0};
	task = moq_client_connect(retrying, "gopher://127.0.0.1:1", on_session, &undialable);
	if (!pump(&undialable.done, 5000)) {
		fprintf(stderr, "undialable connect timed out\n");
		abort();
	}
	moq_task_free(task);
	CHECK(undialable.error);
	CHECK(undialable.error->tag == MOQ_ERROR_REFUSED);
	moq_error_free(undialable.error);
	moq_client_free(retrying);

	/* A read whose frame arrives just before shutdown has its callback in flight, so it may run
     * while moq_shutdown drains the dispatcher; none may run once it returns, even as the
     * handles are freed afterward. */
	moq_origin_producer *late_origin = moq_origin_producer_new(&origin_config);
	moq_route_options late_options = moq_route_options_default();
	late_options.hidden = true;
	moq_route *late_route = NULL;
	ok(moq_origin_producer_route(late_origin, "late", &late_options, &late_route), "late route");
	moq_broadcast_producer *late_broadcast = moq_route_broadcast(late_route);
	moq_route_free(late_route);
	moq_track_producer *late_track = NULL;
	ok(moq_broadcast_producer_publish_track(late_broadcast, "data", &info, &late_track), "late track");
	moq_ordered_track_consumer *late = NULL;
	ok(moq_track_producer_consume_ordered(late_track, NULL, &late), "late consume ordered");
	result in_flight = {0};
	task = moq_ordered_track_consumer_read_frame(late, on_late, &in_flight);
	ok(moq_track_producer_write_frame(late_track, &frame), "late write");

	/* Stop the runtime and the dispatcher before the process tears down. */
	moq_shutdown();
	shut_down = true;

	/* Shutdown may have cancelled the read before it saw the frame. */
	if (in_flight.done && in_flight.error) {
		CHECK(in_flight.error->tag == MOQ_ERROR_CANCELLED);
		moq_error_free(in_flight.error);
	} else if (in_flight.done) {
		moq_frame_free(in_flight.value);
	}
	moq_task_free(task);
	moq_ordered_track_consumer_free(late);
	moq_track_producer_free(late_track);
	moq_broadcast_producer_free(late_broadcast);
	moq_origin_producer_free(late_origin);

	printf("probe: ok\n");
	return 0;
}
