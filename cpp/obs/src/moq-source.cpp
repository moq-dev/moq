// SPDX-License-Identifier: GPL-2.0-or-later
#include <obs-module.h>
#include <util/util_uint64.h>

#include <moq/moq.hpp>

#include <algorithm>
#include <chrono>
#include <cstring>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <tuple>
#include <type_traits>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>

#ifdef _WIN32
#define strncasecmp _strnicmp
#endif

#include "moq-dial.h"
#include "moq-implementation.h"
#include "moq-source.h"
#include "moq-url.h"
#include "moq-worker.h"
#include "logger.h"

// moq-mux's DELAY_MAX, in nanoseconds: the cap on a playout delay and on a catalog warmup.
static constexpr uint64_t kDelayMax = 10'000'000'000;
// The furthest any Latest join reaches back: the longest playout delay plus the longest warmup.
static constexpr uint64_t kResumeReach = 2 * kDelayMax;

namespace {

struct moq_source;

// A track timestamp in the nanoseconds OBS stamps media with, floored when the scale does not
// divide a second evenly into nanoseconds. Decoded media is always scaled; an unscaled group
// key has no time, so it maps to zero rather than dividing by a missing scale.
static uint64_t moq_source_nanoseconds(const moq::Timestamp &timestamp)
{
	if (!timestamp.scale)
		return 0;
	return util_mul_div64(timestamp.value, 1'000'000'000, *timestamp.scale);
}

// How a decoded audio rendition reaches OBS: the channel count moq-audio remixes to, the
// OBS layout that places those channels, and the rate moq-audio resamples to.
struct AudioLayout {
	uint32_t channels = 0;
	enum speaker_layout speakers = SPEAKERS_UNKNOWN;
	uint32_t sample_rate = 0;
};

// One subscribed track: what it is, the decoding consumer once subscribed, and the pending
// call that subscribes or reads its next frame. Dropping it cancels that call and releases
// the decoder.
struct Track {
	Track(const char *kind, std::string id) : kind(kind), id(std::move(id)) {}

	// "Video" or "Audio", for the log.
	const char *kind;
	// The rendition's catalog ID.
	std::string id;
	// The publisher identity the track reads, so a newer one resubscribes even an unchanged rendition.
	uint64_t identity = 0;
	// The rendition the decoder was built from.
	std::optional<moq::Video> video_config;
	std::optional<moq::Audio> audio_config;
	AudioLayout audio_layout;
	uint64_t audio_frames = 0;
	// The size of the last picture handed to OBS, to log the first and each change.
	uint32_t video_width = 0;
	uint32_t video_height = 0;
	// A read failed with nothing delivered since, so another failure fails the track.
	bool refused = false;
	// A read failed at some point. moq-mux reports a track's own error once and then reads as
	// ended, so an end after a failure may be that error's.
	bool erred = false;
	// A candidate that decoded a frame, which the audio it replaces holds its output for.
	bool decoding = false;
	// Where the audio the rendition this one replaces output ends, in OBS nanoseconds, until a
	// frame passes it.
	std::optional<uint64_t> resume;
	// Where the newest frame this track read starts, in OBS nanoseconds.
	uint64_t latest = 0;
	// For a decoding candidate, how far the audio it replaces may read on without it decoding
	// another frame before it counts as stalled, in OBS nanoseconds.
	uint64_t deadline = 0;

	// moq-video and moq-audio decode inside moq-ffi; each read is a decoded picture or PCM.
	std::shared_ptr<moq::VideoConsumer> video_consumer;
	std::shared_ptr<moq::AudioConsumer> audio_consumer;
	std::optional<moq::Continuation> call;
};

// A catalog rendition selection may pick, and whether it failed before delivering anything,
// at setup or after, so selection skips it while the catalog lists it unchanged.
template<typename Config> struct Rendition {
	std::string id;
	Config config;
	bool failed = false;
};

// Everything one connect owns, from the client to the tracks. A reconnect, a
// settings change, a terminal failure, or destroy drops it whole, which cancels
// every pending call it holds.
struct Connection {
	uint64_t revision = 0;
	std::string url;
	std::string broadcast;

	std::shared_ptr<moq::Client> client;
	std::shared_ptr<moq::Session> session;
	std::shared_ptr<moq::Following> announced;

	// How many publisher identities `announced` has handed out; the newest is the one read.
	uint64_t identity = 0;
	std::shared_ptr<moq::BroadcastConsumer> consumer;
	std::shared_ptr<moq::MediaCatalogConsumer> catalog;

	// The connect, then the session's lifecycle revisions.
	std::optional<moq::Continuation> session_call;
	// Waiting for the next publisher identity.
	std::optional<moq::Continuation> available_call;
	// Subscribing to the identity's catalog, then its next update.
	std::optional<moq::Continuation> catalog_call;

	std::shared_ptr<Track> video;
	std::shared_ptr<Track> audio;
	std::shared_ptr<Track> pending_video;
	std::shared_ptr<Track> pending_audio;

	// The newest catalog's enabled renditions, best first: what selection walks, again after
	// every failure.
	std::vector<Rendition<moq::Video>> video_renditions;
	std::vector<Rendition<moq::Audio>> audio_renditions;

	// Where the audio output so far ends, which a replacement on the same timeline resumes at,
	// even once the track that output it has failed. Set only by a rendition on the catalog's
	// own broadcast: a sibling's publisher can restart unseen while the catalog stays online.
	struct AudioEnd {
		// In OBS nanoseconds.
		uint64_t at;
		// The publisher identity that output it.
		uint64_t identity;
	};
	std::optional<AudioEnd> audio_end;
};

struct moq_source {
	obs_source_t *source = nullptr;

	// Guards everything below. Every continuation takes it, so it also serializes
	// them against update and destroy on the OBS threads.
	std::mutex mutex;

	// Settings - current active connection settings
	std::string url;
	std::string broadcast;
	std::string token;
	bool keylog = false;

	// The current connection, or null while disconnected. A continuation for any
	// other connection is stale and returns without touching anything.
	std::shared_ptr<Connection> connection;

	// The OBS mixer's rate, which audio is resampled to so OBS need not resample it
	// again. Zero when OBS has no audio output. Set once at create.
	uint32_t sample_rate = 0;

	// Runs every continuation; destroy stops it before freeing the source.
	MoQWorker worker;
};

} // namespace

// Forward declarations
static void moq_source_update(void *data, obs_data_t *settings);
static void moq_source_destroy(void *data);
static obs_properties_t *moq_source_properties(void *data);
static void moq_source_get_defaults(obs_data_t *settings);

// Helper functions
static void moq_source_reconnect(struct moq_source *ctx);
static void moq_source_disconnect_locked(struct moq_source *ctx);
static void moq_source_blank_video(struct moq_source *ctx);
static void moq_source_on_connect(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  moq::expected<std::shared_ptr<moq::Session>> result);
static void moq_source_next_broadcast(struct moq_source *ctx, const std::shared_ptr<Connection> &conn);
static void moq_source_on_broadcast(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				    moq::expected<std::shared_ptr<moq::BroadcastConsumer>> result);
static void moq_source_on_catalogs(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				   moq::expected<std::shared_ptr<moq::MediaCatalogConsumer>> result);
static void moq_source_watch_state(struct moq_source *ctx, const std::shared_ptr<Connection> &conn);
static void moq_source_on_state(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				moq::expected<moq::ConnectionState> result);
static void moq_source_on_catalog(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  moq::expected<std::optional<moq::Catalog>> result);
static void moq_source_next_catalog(struct moq_source *ctx, const std::shared_ptr<Connection> &conn);
static void moq_source_clear_video_locked(struct moq_source *ctx);
static void moq_source_subscribe_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				       const moq::Catalog &catalog);
static void moq_source_select_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn);
static void moq_source_clear_audio_locked(struct moq_source *ctx);
static void moq_source_subscribe_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				       const moq::Catalog &catalog);
static void moq_source_select_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn);
static bool moq_source_same_video(const std::string &old_id, const moq::Video &old, const std::string &id,
				  const moq::Video &config);
static bool moq_source_same_audio(const std::string &old_id, const moq::Audio &old, const std::string &id,
				  const moq::Audio &config);

// Wraps a continuation so it runs under ctx->mutex, and only while `conn` is still
// the source's connection. Dropping a connection cancels its calls, but a result
// that already completed may be queued on the worker by then.
template<typename Output, typename Callback>
static std::function<void(Output)> moq_source_current(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
						      Callback callback)
{
	return [ctx, weak = std::weak_ptr<Connection>(conn), callback = std::move(callback)](Output output) {
		std::lock_guard<std::mutex> lock(ctx->mutex);
		auto current = weak.lock();
		if (!current || current != ctx->connection)
			return;
		callback(ctx, current, std::move(output));
	};
}

// Wraps a continuation so it also runs only while `conn` reads the publisher identity it
// was issued for. Replacing the identity cancels its calls, but a result may be queued.
template<typename Output>
static std::function<void(Output)>
moq_source_identity_current(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
			    void (*callback)(struct moq_source *, const std::shared_ptr<Connection> &, Output))
{
	return moq_source_current<Output>(ctx, conn,
					  [identity = conn->identity, callback](struct moq_source *ctx,
										const std::shared_ptr<Connection> &conn,
										Output output) {
						  if (conn->identity == identity)
							  callback(ctx, conn, std::move(output));
					  });
}

static void *moq_source_create(obs_data_t *settings, obs_source_t *source)
{
	auto *ctx = new moq_source();
	ctx->source = source;
	obs_audio_info audio = {};
	if (obs_get_audio_info(&audio))
		ctx->sample_rate = audio.samples_per_sec;

	// Dimensions will be set dynamically from the stream.

	// Load settings from OBS - this will auto-connect if settings are valid
	// (moq_source_update detects settings changed from empty and reconnects)
	moq_source_update(ctx, settings);

	return ctx;
}

static void moq_source_destroy(void *data)
{
	auto *ctx = static_cast<struct moq_source *>(data);

	{
		// Dropping the connection cancels every call it had pending.
		std::lock_guard<std::mutex> lock(ctx->mutex);
		moq_source_disconnect_locked(ctx);
	}

	// Drops whatever is still queued and waits out a continuation in flight, which
	// may be parked on ctx->mutex; so this must not hold it. Nothing touches ctx
	// once it returns.
	ctx->worker.Stop();

	delete ctx;
}

// Relay URLs can embed credentials (userinfo) or a query/path token; MoQRedactUrl
// strips those for logging (see moq-url.h).

static void moq_source_update(void *data, obs_data_t *settings)
{
	auto *ctx = static_cast<struct moq_source *>(data);

	const char *url_value = obs_data_get_string(settings, "url");
	const char *broadcast_value = obs_data_get_string(settings, "broadcast");
	const std::string url = url_value ? url_value : "";
	const std::string broadcast = broadcast_value ? broadcast_value : "";
	const char *token_value = obs_data_get_string(settings, "bearer_token");
	// Trimmed like the publish dock's token, since a pasted token often carries a stray newline.
	std::string token = token_value ? token_value : "";
	const auto token_start = token.find_first_not_of(" \t\r\n");
	token = token_start == std::string::npos
			? std::string()
			: token.substr(token_start, token.find_last_not_of(" \t\r\n") - token_start + 1);
	const bool keylog = obs_data_get_bool(settings, "quic_keylog");

	bool settings_changed;
	{
		std::lock_guard<std::mutex> lock(ctx->mutex);
		settings_changed = url != ctx->url || broadcast != ctx->broadcast || token != ctx->token ||
				   keylog != ctx->keylog;
		ctx->url = url;
		ctx->broadcast = broadcast;
		ctx->token = token;
		ctx->keylog = keylog;
	}

	// Check if new settings are valid for connection
	const bool valid = !url.empty() && !broadcast.empty();

	// If settings changed and are valid, reconnect
	if (settings_changed && valid) {
		LOG_INFO("Settings changed, reconnecting (url=%s, broadcast=%s)", MoQRedactUrl(url).c_str(),
			 broadcast.c_str());
		moq_source_reconnect(ctx);
	} else if (settings_changed && !valid) {
		LOG_INFO("Settings changed but invalid - disconnecting");
		{
			std::lock_guard<std::mutex> lock(ctx->mutex);
			moq_source_disconnect_locked(ctx);
		}
		moq_source_blank_video(ctx);
	}
}

static void moq_source_get_defaults(obs_data_t *settings)
{
	obs_data_set_default_string(settings, "url", "http://localhost:4443");
	obs_data_set_default_string(settings, "bearer_token", "");
	obs_data_set_default_string(settings, "broadcast", "obs/test");
	obs_data_set_default_bool(settings, "quic_keylog", false);
}

static obs_properties_t *moq_source_properties(void *data)
{
	UNUSED_PARAMETER(data);

	obs_properties_t *props = obs_properties_create();

	obs_properties_add_text(props, "url", "URL", OBS_TEXT_DEFAULT);
	obs_properties_add_text(props, "bearer_token", "Bearer token", OBS_TEXT_PASSWORD);
	obs_properties_add_text(props, "broadcast", "Broadcast", OBS_TEXT_DEFAULT);
	// Writes TLS session secrets to the file SSLKEYLOGFILE names, to decrypt a packet
	// capture; without SSLKEYLOGFILE the dial fails.
	obs_properties_add_bool(props, "quic_keylog", "TLS key log");

	return props;
}

// Tear down the connection after a failure to reach playable media, leaving the
// source disconnected so the next update/reconnect starts clean.
//
// NOTE: Caller must hold ctx->mutex.
static void moq_source_fail_locked(struct moq_source *ctx)
{
	moq_source_disconnect_locked(ctx);
	moq_source_blank_video(ctx);
}

static moq::ClientConfig moq_source_client_config(const moq_source &ctx)
{
	moq::ClientConfig config;
	config.quic.keylog = ctx.keylog;
	if (!ctx.token.empty())
		config.tokens = {ctx.token};
	config.implementation = MoQImplementation();
	return config;
}

static void moq_source_reconnect(struct moq_source *ctx)
{
	std::lock_guard<std::mutex> lock(ctx->mutex);
	moq_source_disconnect_locked(ctx);

	// Blank video while reconnecting to avoid showing stale frames
	moq_source_blank_video(ctx);

	if (!ctx->token.empty()) {
		const auto scheme = ctx->url.substr(0, ctx->url.find(':'));
		if (scheme.empty() ||
		    scheme.find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ") !=
			    std::string::npos ||
		    MoQDial::IsCleartext(scheme)) {
			LOG_ERROR("Bearer token requires a secure relay URL");
			return;
		}
		// Unix dials carry the request target in the URL's path query parameter.
		const bool unix_socket = strncasecmp(scheme.c_str(), "unix", 5) == 0;
		auto target = ctx->url.substr(0, ctx->url.find('#'));
		if (unix_socket)
			target = MoQQueryValue(target, "path").value_or("");
		if (MoQQueryValue(target, "jwt")) {
			LOG_ERROR("Remove the URL's jwt parameter before setting a bearer token");
			return;
		}
	}

	auto conn = std::make_shared<Connection>();
	conn->url = ctx->url;
	conn->broadcast = ctx->broadcast;
	// Neither origin side is wired, so the session's consume side carries the
	// remote's announcements.
	auto client = moq::Client::init(moq_source_client_config(*ctx));
	if (!client) {
		// Already disconnected and blanked above.
		LOG_ERROR("Failed to create MoQ client: %s", client.error().to_string().c_str());
		return;
	}
	conn->client = *client;
	ctx->connection = conn;

	LOG_INFO("Connecting to MoQ server: %s", MoQRedactUrl(conn->url).c_str());

	conn->session_call = conn->client->connect(conn->url).then(
		ctx->worker.Executor(),
		moq_source_current<moq::expected<std::shared_ptr<moq::Session>>>(ctx, conn, moq_source_on_connect));
}

static void moq_source_on_connect(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  moq::expected<std::shared_ptr<moq::Session>> result)
{
	if (!result) {
		LOG_ERROR("MoQ session error: %s", result.error().to_string().c_str());
		moq_source_fail_locked(ctx);
		return;
	}

	conn->session = *result;
	moq_source_on_state(ctx, conn, conn->session->state());
	if (ctx->connection != conn)
		return;

	// Wait for the broadcast to be announced. Announcements arrive over the session
	// after it connects, so resolving against only what is announced *now* would race
	// them and blank the source for a broadcast that is live.
	auto announced = conn->session->consume()->follow(conn->broadcast, nullptr);
	if (!announced) {
		LOG_ERROR("Failed to request broadcast '%s': %s", conn->broadcast.c_str(),
			  announced.error().to_string().c_str());
		moq_source_fail_locked(ctx);
		return;
	}
	conn->announced = *announced;
	LOG_INFO("Requesting broadcast: %s", conn->broadcast.c_str());

	moq_source_next_broadcast(ctx, conn);
}

// Waits for the next publisher identity: the first one announced, then each that takes over
// or returns after the broadcast went offline.
static void moq_source_next_broadcast(struct moq_source *ctx, const std::shared_ptr<Connection> &conn)
{
	conn->available_call = conn->announced->available().then(
		ctx->worker.Executor(), moq_source_current<moq::expected<std::shared_ptr<moq::BroadcastConsumer>>>(
						ctx, conn, moq_source_on_broadcast));
}

static void moq_source_on_broadcast(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				    moq::expected<std::shared_ptr<moq::BroadcastConsumer>> result)
{
	if (!result) {
		LOG_ERROR("Failed to resolve broadcast '%s': %s", conn->broadcast.c_str(),
			  result.error().to_string().c_str());
		moq_source_fail_locked(ctx);
		return;
	}

	// The offline identity's tracks end on their own once its route dies, holding the last
	// frame, so only wait for whatever serves the path next.
	if (!*result) {
		LOG_INFO("Broadcast went offline: %s", conn->broadcast.c_str());
		moq_source_next_broadcast(ctx, conn);
		return;
	}

	// Another identity took over, or the broadcast came back. The previous one's active tracks
	// keep playing until the new catalog's renditions commit, or until they end once its
	// route dies, holding the last frame.
	if (conn->identity++ > 0)
		LOG_INFO("Following a new publisher identity of broadcast: %s", conn->broadcast.c_str());
	conn->consumer = *result;
	conn->catalog.reset();
	conn->pending_video.reset();
	conn->pending_audio.reset();
	conn->video_renditions.clear();
	conn->audio_renditions.clear();

	conn->catalog_call =
		moq::MediaCatalogConsumer::subscribe(conn->consumer, {})
			.then(ctx->worker.Executor(),
			      moq_source_identity_current<moq::expected<std::shared_ptr<moq::MediaCatalogConsumer>>>(
				      ctx, conn, moq_source_on_catalogs));
	moq_source_next_broadcast(ctx, conn);
}

static void moq_source_on_catalogs(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				   moq::expected<std::shared_ptr<moq::MediaCatalogConsumer>> result)
{
	if (!result) {
		// Stop the identity this one replaced too, and wait for the next one.
		LOG_ERROR("Failed to subscribe to catalog: %s", result.error().to_string().c_str());
		moq_source_clear_video_locked(ctx);
		moq_source_clear_audio_locked(ctx);
		moq_source_blank_video(ctx);
		return;
	}

	conn->catalog = *result;
	LOG_INFO("Consuming broadcast: %s", conn->broadcast.c_str());
	moq_source_next_catalog(ctx, conn);
}

// Follows the session's connect and reconnect transitions until it gives up.
static void moq_source_watch_state(struct moq_source *ctx, const std::shared_ptr<Connection> &conn)
{
	conn->session_call =
		conn->session->state_changed(conn->revision)
			.then(ctx->worker.Executor(),
			      moq_source_current<moq::expected<moq::ConnectionState>>(ctx, conn, moq_source_on_state));
}

static void moq_source_on_state(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				moq::expected<moq::ConnectionState> result)
{
	if (!result) {
		// Reconnecting gave up (or the relay refused us). Tear down every
		// subscription, not just the session, and blank to show the error.
		LOG_ERROR("MoQ session error: %s", result.error().to_string().c_str());
		moq_source_fail_locked(ctx);
		return;
	}

	conn->revision = result->revision;
	const auto &phase = result->phase.get_variant();
	std::visit(
		[](const auto &data) {
			using Phase = std::decay_t<decltype(data)>;
			if constexpr (!std::is_same_v<Phase, moq::ConnectionPhase::kConnected> &&
				      !std::is_same_v<Phase, moq::ConnectionPhase::kUnknown>) {
				if (data.failure)
					LOG_WARNING("MoQ connection attempt failed: %s",
						    data.failure->to_string().c_str());
			}
		},
		phase);
	if (std::holds_alternative<moq::ConnectionPhase::kClosed>(phase)) {
		moq_source_fail_locked(ctx);
		return;
	}
	if (std::holds_alternative<moq::ConnectionPhase::kConnected>(phase))
		LOG_INFO("MoQ session connected (connect %llu)", (unsigned long long)result->connects);

	moq_source_watch_state(ctx, conn);
}

static void moq_source_next_catalog(struct moq_source *ctx, const std::shared_ptr<Connection> &conn)
{
	conn->catalog_call = conn->catalog->next().then(
		ctx->worker.Executor(), moq_source_identity_current<moq::expected<std::optional<moq::Catalog>>>(
						ctx, conn, moq_source_on_catalog));
}

static void moq_source_on_catalog(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  moq::expected<std::optional<moq::Catalog>> result)
{
	if (!result) {
		LOG_ERROR("Catalog subscription error: %s", result.error().to_string().c_str());
		moq_source_blank_video(ctx);
		return;
	}
	if (!*result) {
		LOG_DEBUG("Catalog subscription closed cleanly");
		return;
	}

	LOG_INFO("Catalog update received");
	// Audio and video are independent catalog sections. Attempt both from this
	// update, even when either rendition is absent or unsupported.
	moq_source_subscribe_video(ctx, conn, **result);
	moq_source_subscribe_audio(ctx, conn, **result);
	moq_source_next_catalog(ctx, conn);
}

template<typename Rendition> using CatalogEntry = std::pair<const std::string, Rendition>;

// A catalog section's renditions best first, by the key `rank` gives each (highest first),
// with exact ties in name order: the order hang's `ranked()` gives.
template<typename Rendition, typename Rank>
static std::vector<const CatalogEntry<Rendition> *>
moq_source_ranked(const std::unordered_map<std::string, Rendition> &renditions, Rank rank)
{
	std::vector<const CatalogEntry<Rendition> *> ranked;
	ranked.reserve(renditions.size());
	for (const auto &entry : renditions)
		ranked.push_back(&entry);
	std::sort(ranked.begin(), ranked.end(), [&](const auto *a, const auto *b) {
		const auto x = rank(a->second);
		const auto y = rank(b->second);
		return x != y ? x > y : a->first < b->first;
	});
	return ranked;
}

// hang's `Video::ranked`: enabled, then preference, then coded area, then bitrate. An unknown
// size or bitrate ranks below a known one, and the area is 64-bit so a large picture never wraps.
static std::vector<const CatalogEntry<moq::Video> *>
moq_source_ranked_video(const std::unordered_map<std::string, moq::Video> &renditions)
{
	return moq_source_ranked(renditions, [](const moq::Video &config) {
		const uint64_t area = config.coded ? uint64_t{config.coded->width} * config.coded->height : 0;
		return std::make_tuple(config.enabled, config.preference, area, config.bitrate);
	});
}

// hang's `Audio::ranked`: enabled, then bitrate, then sample rate, then channel count.
static std::vector<const CatalogEntry<moq::Audio> *>
moq_source_ranked_audio(const std::unordered_map<std::string, moq::Audio> &renditions)
{
	return moq_source_ranked(renditions, [](const moq::Audio &config) {
		return std::make_tuple(config.enabled, config.bitrate, config.sample_rate, config.channel_count);
	});
}

// The ranked renditions to try in turn: the enabled ones, since a consumer must not select a
// disabled rendition.
template<typename Rendition>
static std::vector<const CatalogEntry<Rendition> *>
moq_source_candidates(std::vector<const CatalogEntry<Rendition> *> ranked)
{
	ranked.erase(std::remove_if(ranked.begin(), ranked.end(),
				    [](const auto *entry) { return !entry->second.enabled; }),
		     ranked.end());
	return ranked;
}

static void moq_source_read_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  const std::shared_ptr<Track> &track);

// The track, while it is still the connection's current video or audio track.
static std::shared_ptr<Track> moq_source_track(const Connection &conn, const std::weak_ptr<Track> &weak)
{
	auto track = weak.lock();
	return track && (track == conn.video || track == conn.audio || track == conn.pending_video ||
			 track == conn.pending_audio)
		       ? track
		       : nullptr;
}

// Wraps a track's continuation so it runs only while `track` is still current.
template<typename Output>
static std::function<void(Output)>
moq_source_track_current(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
			 const std::shared_ptr<Track> &track,
			 void (*callback)(struct moq_source *, const std::shared_ptr<Connection> &,
					  const std::shared_ptr<Track> &, Output))
{
	return moq_source_current<Output>(ctx, conn,
					  [weak = std::weak_ptr<Track>(track),
					   callback](struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
						     Output output) {
						  if (auto track = moq_source_track(*conn, weak))
							  callback(ctx, conn, track, std::move(output));
					  });
}

// A track failed, or ended before delivering anything. A candidate that never delivered marks
// its rendition failed, so selection skips it while the catalog lists it unchanged; a playing
// track is released, its last output staying on screen. Selection then runs again, which
// resubscribes a released track's rendition afresh: that one must deliver before another
// failure can do it again, so retrying is paced by the media rather than by how fast setup fails.
template<typename Config>
static void moq_source_fail(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
			    const std::shared_ptr<Track> &track, std::shared_ptr<Track> &active,
			    std::shared_ptr<Track> &pending, std::vector<Rendition<Config>> &renditions,
			    const Config &config,
			    bool (*same)(const std::string &, const Config &, const std::string &, const Config &),
			    void (*select)(struct moq_source *, const std::shared_ptr<Connection> &))
{
	if (track == active) {
		active.reset();
	} else {
		for (auto &rendition : renditions)
			rendition.failed |= same(rendition.id, rendition.config, track->id, config);
	}
	if (track == pending)
		pending.reset();
	select(ctx, conn);
}

static void moq_source_fail_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  const std::shared_ptr<Track> &track)
{
	moq_source_fail(ctx, conn, track, conn->video, conn->pending_video, conn->video_renditions,
			*track->video_config, moq_source_same_video, moq_source_select_video);
}

static void moq_source_fail_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  const std::shared_ptr<Track> &track)
{
	moq_source_fail(ctx, conn, track, conn->audio, conn->pending_audio, conn->audio_renditions,
			*track->audio_config, moq_source_same_audio, moq_source_select_audio);
}

// A read failed, or its picture would not convert. moq-video and moq-audio read on past an
// access unit their decoder refuses, so a playing track that delivered since its last failure
// reads on, losing that one picture or packet. A failure that repeats, such as a lost decoder
// session, fails the track on its next read, and a subscription that ended in error fails it
// at the end that follows; so does any failure of a candidate.
static void moq_source_refused_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				     const std::shared_ptr<Track> &track)
{
	track->erred = true;
	if (track == conn->video && !track->refused) {
		track->refused = true;
		moq_source_read_video(ctx, conn, track);
		return;
	}
	moq_source_fail_video(ctx, conn, track);
}

static void moq_source_read_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  const std::shared_ptr<Track> &track);

static void moq_source_refused_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				     const std::shared_ptr<Track> &track)
{
	track->erred = true;
	if (track == conn->audio && !track->refused) {
		track->refused = true;
		moq_source_read_audio(ctx, conn, track);
		return;
	}
	moq_source_fail_audio(ctx, conn, track);
}

static void moq_source_on_video_subscribed(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
					   const std::shared_ptr<Track> &track,
					   moq::expected<std::shared_ptr<moq::VideoConsumer>> result)
{
	if (!result) {
		// Whether the decoder refused the rendition, its device faulted, or the peer refused the
		// subscription, the next ranked rendition may still play.
		LOG_ERROR("Failed to subscribe to %s track: %s", track->kind, result.error().to_string().c_str());
		moq_source_fail_video(ctx, conn, track);
		return;
	}
	track->video_consumer = *result;
	LOG_INFO("Subscribed to %s track successfully", track->kind);
	moq_source_read_video(ctx, conn, track);
}

// Hands OBS one decoded picture as RGBA. moq-video converts it with the color space the
// bitstream declares (or the one its size implies), and the frame is released as soon as
// the pixels are copied out, so the decoder's buffer pool never waits on OBS.
static bool moq_source_output_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				    const std::shared_ptr<Track> &track,
				    std::shared_ptr<moq::VideoDecodedFrame> decoded)
{
	auto pixels = decoded->pixels(moq::VideoPixelFormat::rgba());
	if (!pixels) {
		LOG_ERROR("Failed to convert decoded video frame: %s", pixels.error().to_string().c_str());
		return false;
	}
	obs_source_frame frame = {};
	frame.width = decoded->width();
	frame.height = decoded->height();
	frame.timestamp = moq_source_nanoseconds(decoded->timestamp());
	decoded.reset();
	frame.format = VIDEO_FORMAT_RGBA;
	frame.data[0] = pixels->data();
	frame.linesize[0] = frame.width * 4;

	if (frame.width != track->video_width || frame.height != track->video_height) {
		LOG_INFO("%s video frame output: %ux%u", track->video_width ? "Resized" : "First", frame.width,
			 frame.height);
		track->video_width = frame.width;
		track->video_height = frame.height;
	}
	// Commit only once a picture decodes and converts, under the same lock as output, so a
	// replaced track can never show a picture afterwards.
	if (track == conn->pending_video)
		conn->video = std::move(conn->pending_video);
	track->refused = false;
	// OBS copies the picture before returning.
	obs_source_output_video(ctx->source, &frame);
	return true;
}

// One decoded read: a picture for OBS, or a break moq-video has already drained the decoder
// ahead of, which leaves nothing to do but read on.
static void moq_source_on_video_read(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				     const std::shared_ptr<Track> &track,
				     moq::expected<std::optional<moq::VideoRead>> result)
{
	if (!result) {
		LOG_ERROR("%s track error: %s", track->kind, result.error().to_string().c_str());
		moq_source_refused_video(ctx, conn, track);
		return;
	}
	// The pictures the decoder held back have already been read, so a candidate that ends
	// here never decoded one and leaves playback alone. A playing track that ends holds its
	// last picture, unless a read failed first: then the end may be that failure's, and the
	// rendition subscribes again.
	if (!*result) {
		LOG_DEBUG("%s track closed cleanly", track->kind);
		if (track == conn->pending_video || track->erred)
			moq_source_fail_video(ctx, conn, track);
		return;
	}
	const auto *read = std::get_if<moq::VideoRead::kFrame>(&(*result)->get_variant());
	if (read) {
		auto decoded = read->frame;
		// Only `decoded` may hold the decoder's buffer, so outputting it releases the buffer.
		result = std::optional<moq::VideoRead>{};
		// A picture that cannot convert counts as a failed read.
		if (!moq_source_output_video(ctx, conn, track, std::move(decoded))) {
			moq_source_refused_video(ctx, conn, track);
			return;
		}
	}
	moq_source_read_video(ctx, conn, track);
}

// Reads the track one decoded picture at a time.
static void moq_source_read_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  const std::shared_ptr<Track> &track)
{
	track->call = track->video_consumer->next().then(
		ctx->worker.Executor(), moq_source_track_current<moq::expected<std::optional<moq::VideoRead>>>(
						ctx, conn, track, moq_source_on_video_read));
}

// An audio track's current playout delay, in OBS nanoseconds.
static uint64_t moq_source_audio_delay(const Track &track)
{
	return std::chrono::duration_cast<std::chrono::nanoseconds>(track.audio_consumer->delay()).count();
}

// Whether an audio track is served by the catalog's own broadcast rather than a sibling.
static bool moq_source_audio_own_broadcast(const Track &track)
{
	return !track.audio_config->broadcast || track.audio_config->broadcast->empty();
}

// An audio track's catalog warmup, capped as moq-audio caps it, in OBS nanoseconds.
static uint64_t moq_source_audio_warmup(const Track &track)
{
	if (!track.audio_config || !track.audio_config->warmup)
		return 0;
	const auto warmup = std::chrono::duration_cast<std::chrono::nanoseconds>(*track.audio_config->warmup);
	return std::min(static_cast<uint64_t>(warmup.count()), kDelayMax);
}

// Takes one decoded read under the source lock. A candidate's first frame commits it, and
// any failure fails the track. On a frame `audio` points into it, for output once the lock
// is released. A gap, encoder end, or unknown read needs nothing here: OBS buffers by
// timestamp, so the next frame resumes wherever its timestamp lands.
static bool moq_source_on_audio_read(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				     const std::shared_ptr<Track> &track,
				     const moq::expected<std::optional<moq::AudioRead>> &result,
				     obs_source_audio &audio)
{
	if (!result) {
		LOG_ERROR("Audio track error: %s", result.error().to_string().c_str());
		moq_source_refused_audio(ctx, conn, track);
		return false;
	}
	if (!*result) {
		LOG_DEBUG("Audio track closed cleanly");
		if (track == conn->pending_audio || track->erred)
			moq_source_fail_audio(ctx, conn, track);
		return false;
	}

	const auto *read = std::get_if<moq::AudioRead::kFrame>(&(*result)->get_variant());
	if (!read) {
		moq_source_read_audio(ctx, conn, track);
		return false;
	}

	// moq-audio delivers whole planar float samples in the layout the track asked for.
	const auto &frame = read->frame;
	const auto &layout = track->audio_layout;
	const size_t plane = frame.data.size() / layout.channels;
	if (plane == 0 || plane % sizeof(float) != 0 || plane * layout.channels != frame.data.size()) {
		LOG_ERROR("Decoded audio frame of %zu bytes is not whole %u-channel samples", frame.data.size(),
			  layout.channels);
		moq_source_fail_audio(ctx, conn, track);
		return false;
	}
	const uint64_t frames = plane / sizeof(float);
	// The same broadcast timeline video stamps, in the nanoseconds OBS expects.
	const uint64_t timestamp = moq_source_nanoseconds(frame.timestamp);
	// A candidate's Latest join reaches back over audio the rendition it replaces already
	// output, so it resumes where that ended, fixed at its first decoded frame: the old one holds
	// its output from then, or a candidate trailing it would never catch up. Only the same
	// publisher identity's own broadcast provably continues that timeline. A sibling broadcast's
	// publisher can restart without a new identity, so a sibling rendition plays whole and may
	// replay up to its delay plus warmup rather than drop fresh audio.
	const bool own = moq_source_audio_own_broadcast(*track);
	if (track == conn->pending_audio) {
		if (!track->decoding && own && conn->audio_end && conn->audio_end->identity == track->identity)
			track->resume = conn->audio_end->at;
		track->decoding = true;
		// Each frame of a healthy candidate lands within its playout delay of the last, and the
		// old one's within its own, so a candidate silent for both plus its warmup has stalled.
		if (conn->audio)
			track->deadline = conn->audio->latest + moq_source_audio_delay(*track) +
					  moq_source_audio_warmup(*track) + moq_source_audio_delay(*conn->audio);
	}
	track->latest = timestamp;
	// It still reads, so it plays on if the candidate fails or stalls before its first output.
	if (track == conn->audio && conn->pending_audio && conn->pending_audio->decoding) {
		if (timestamp <= conn->pending_audio->deadline) {
			moq_source_read_audio(ctx, conn, track);
			return false;
		}
		// A stall is not a refusal, so the rendition stays selectable: the next catalog may
		// pick it again.
		LOG_WARNING("Replacement audio track stalled, keeping the current one");
		conn->pending_audio.reset();
	}
	// A frame further back than any join reaches is on a timeline that does not continue the
	// old one, so it plays whole.
	uint64_t skip = 0;
	if (track->resume) {
		const uint64_t at = *track->resume;
		if (timestamp < at && at - timestamp <= kResumeReach) {
			skip = std::min(frames, ((at - timestamp) * layout.sample_rate + 500'000'000) / 1'000'000'000);
			if (skip == frames) {
				moq_source_read_audio(ctx, conn, track);
				return false;
			}
		}
		track->resume.reset();
	}
	for (uint32_t i = 0; i < layout.channels; i++)
		audio.data[i] = frame.data.data() + i * plane + skip * sizeof(float);
	audio.frames = static_cast<uint32_t>(frames - skip);
	audio.speakers = layout.speakers;
	audio.format = AUDIO_FORMAT_FLOAT_PLANAR;
	audio.samples_per_sec = layout.sample_rate;
	audio.timestamp = timestamp + skip * 1'000'000'000 / layout.sample_rate;
	if (own)
		conn->audio_end = Connection::AudioEnd{
			audio.timestamp + uint64_t(audio.frames) * 1'000'000'000 / layout.sample_rate, track->identity};
	else
		conn->audio_end.reset();

	if (track == conn->pending_audio)
		conn->audio = std::move(conn->pending_audio);
	track->refused = false;
	if (++track->audio_frames == 1)
		LOG_INFO("First audio frame output: %u samples, %u Hz, %u ch", audio.frames, layout.sample_rate,
			 layout.channels);
	moq_source_read_audio(ctx, conn, track);
	return true;
}

// Reads the audio track one decoded frame at a time. Unlike the other continuations, this
// one hands the frame to OBS after releasing the source lock, so OBS never runs under it.
static void moq_source_read_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				  const std::shared_ptr<Track> &track)
{
	track->call = track->audio_consumer->next().then(
		ctx->worker.Executor(),
		[ctx, weak_conn = std::weak_ptr<Connection>(conn),
		 weak_track = std::weak_ptr<Track>(track)](moq::expected<std::optional<moq::AudioRead>> result) {
			obs_source_audio audio = {};
			{
				std::lock_guard<std::mutex> lock(ctx->mutex);
				auto conn = weak_conn.lock();
				if (!conn || conn != ctx->connection)
					return;
				auto track = moq_source_track(*conn, weak_track);
				if (!track || !moq_source_on_audio_read(ctx, conn, track, result, audio))
					return;
			}
			// `result` owns the samples, and OBS copies them before returning. Destroy
			// waits out this continuation, so ctx is still alive.
			obs_source_output_audio(ctx->source, &audio);
		});
}

static void moq_source_on_audio_subscribed(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
					   const std::shared_ptr<Track> &track,
					   moq::expected<std::shared_ptr<moq::AudioConsumer>> result)
{
	if (!result) {
		LOG_ERROR("Failed to subscribe to Audio track: %s", result.error().to_string().c_str());
		moq_source_fail_audio(ctx, conn, track);
		return;
	}
	track->audio_consumer = *result;
	LOG_INFO("Subscribed to Audio track successfully");
	moq_source_read_audio(ctx, conn, track);
}

// The channels moq-audio should remix a rendition to, and where OBS puts them. A count
// names moq-audio's default layout by the WAVE convention: 3 is 2.1, 4 quad, 5 5.0, 6 5.1,
// 7 6.1, 8 7.1. OBS has no quad, 5.0, or 6.1 (its 4.0 and 4.1 put a center where quad has
// a back pair), so those are upmixed to the smallest OBS layout holding every speaker.
// Any other count has no speaker positions to place.
static std::optional<AudioLayout> moq_source_audio_layout(uint32_t channels)
{
	switch (channels) {
	case 1:
		return AudioLayout{1, SPEAKERS_MONO};
	case 2:
		return AudioLayout{2, SPEAKERS_STEREO};
	case 3:
		return AudioLayout{3, SPEAKERS_2POINT1};
	case 4:
	case 5:
	case 6:
		return AudioLayout{6, SPEAKERS_5POINT1};
	case 7:
	case 8:
		return AudioLayout{8, SPEAKERS_7POINT1};
	default:
		return std::nullopt;
	}
}

static bool moq_source_same_container(const moq::Container &a, const moq::Container &b)
{
	const auto &x = a.get_variant();
	const auto &y = b.get_variant();
	if (x.index() != y.index())
		return false;
	const auto *cmaf = std::get_if<moq::Container::kCmaf>(&x);
	return !cmaf || cmaf->init == std::get<moq::Container::kCmaf>(y).init;
}

// Whether two catalog entries are the same rendition. Metadata such as the label or bitrate
// may change; the track, its broadcast and everything its decoder is built from may not.
static bool moq_source_same_video(const std::string &old_id, const moq::Video &old, const std::string &id,
				  const moq::Video &config)
{
	// The same track under a new catalog ID is the same rendition.
	if (old.track.value_or(old_id) != config.track.value_or(id))
		return false;
	const bool same_coded =
		old.coded.has_value() == config.coded.has_value() &&
		(!old.coded || (old.coded->width == config.coded->width && old.coded->height == config.coded->height));
	return old.broadcast == config.broadcast && old.codec == config.codec &&
	       old.description == config.description && same_coded &&
	       moq_source_same_container(old.container, config.container);
}

static bool moq_source_same_audio(const std::string &old_id, const moq::Audio &old, const std::string &id,
				  const moq::Audio &config)
{
	// The same track under a new catalog ID is the same rendition.
	if (old.track.value_or(old_id) != config.track.value_or(id))
		return false;
	return old.broadcast == config.broadcast && old.codec == config.codec &&
	       old.description == config.description && old.sample_rate == config.sample_rate &&
	       old.channel_count == config.channel_count && moq_source_same_container(old.container, config.container);
}

// Whether `track` already plays or sets up this rendition.
static bool moq_source_is_video(const Track *track, const std::string &id, const moq::Video &config)
{
	return track && moq_source_same_video(track->id, *track->video_config, id, config);
}

static bool moq_source_is_audio(const Track *track, const std::string &id, const moq::Audio &config)
{
	return track && moq_source_same_audio(track->id, *track->audio_config, id, config);
}

// Whether a failure still applies to an updated rendition. Video decoders ignore the bitrate,
// so changing it keeps a fallback waiting on its first picture; PCM's decoder checks it.
static bool moq_source_video_unchanged(const Rendition<moq::Video> &old, const Rendition<moq::Video> &next)
{
	return moq_source_same_video(old.id, old.config, next.id, next.config);
}

static bool moq_source_audio_unchanged(const Rendition<moq::Audio> &old, const Rendition<moq::Audio> &next)
{
	return old.config.bitrate == next.config.bitrate &&
	       moq_source_same_audio(old.id, old.config, next.id, next.config);
}

// Replaces the renditions selection walks with the newest catalog's enabled ones. A failure
// carries over only to a rendition listed unchanged under the same ID, so the list never
// outgrows the catalog, and one the publisher changes, or disables and enables again, gets
// another try.
template<typename Config>
static void moq_source_renew(std::vector<Rendition<Config>> &renditions,
			     const std::vector<const CatalogEntry<Config> *> &candidates,
			     bool (*unchanged)(const Rendition<Config> &, const Rendition<Config> &))
{
	std::unordered_map<std::string_view, const Rendition<Config> *> failed;
	for (const auto &old : renditions) {
		if (old.failed)
			failed.emplace(old.id, &old);
	}
	std::vector<Rendition<Config>> next;
	next.reserve(candidates.size());
	for (const auto *entry : candidates) {
		auto &rendition = next.emplace_back(Rendition<Config>{entry->first, entry->second});
		const auto old = failed.find(rendition.id);
		rendition.failed = old != failed.end() && unchanged(*old->second, rendition);
	}
	renditions = std::move(next);
}

// Subscribe to the best video rendition moq-video decodes. The current track keeps
// playing until a replacement delivers, and for good when no rendition can replace it.
static void moq_source_subscribe_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				       const moq::Catalog &catalog)
{
	const auto candidates = moq_source_candidates(moq_source_ranked_video(catalog.video));
	moq_source_renew(conn->video_renditions, candidates, moq_source_video_unchanged);
	if (candidates.empty()) {
		LOG_INFO("Catalog has no enabled video rendition; audio only");
		moq_source_clear_video_locked(ctx);
		moq_source_blank_video(ctx);
		return;
	}
	moq_source_select_video(ctx, conn);
}

// Subscribes to the best rendition not already playing, pending, or failed (following its
// broadcast and track), then reads it, each as a call the track owns, so replacing or
// dropping the track cancels whichever one is in flight.
static void moq_source_select_video(struct moq_source *ctx, const std::shared_ptr<Connection> &conn)
{
	for (const auto &[id, config, failed] : conn->video_renditions) {
		if (moq_source_is_video(conn->video.get(), id, config) && conn->video->identity == conn->identity) {
			conn->pending_video.reset();
			return;
		}
		// Keep the in-flight setup: a metadata-only update must not restart it.
		if (moq_source_is_video(conn->pending_video.get(), id, config))
			return;
		if (failed)
			continue;

		LOG_INFO("Subscribing to video track (%s)", config.codec.c_str());
		auto track = std::make_shared<Track>("Video", id);
		track->identity = conn->identity;
		track->video_config = config;
		conn->pending_video = track;

		// Decoded to CPU memory, for OBS's async video path.
		moq::VideoDecoderOutput output{};
		track->call =
			moq::VideoConsumer::subscribe(conn->consumer, {id, config, std::move(output)})
				.then(ctx->worker.Executor(),
				      moq_source_track_current<moq::expected<std::shared_ptr<moq::VideoConsumer>>>(
					      ctx, conn, track, moq_source_on_video_subscribed));
		return;
	}
	conn->pending_video.reset();
}

// Subscribe to the best audio rendition OBS has a speaker layout for, decoded by moq-audio
// to OBS's rate. A broadcast with no audio rendition stays video-only (not an error), and
// the current track keeps playing when no rendition can replace it.
static void moq_source_subscribe_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn,
				       const moq::Catalog &catalog)
{
	const auto candidates = moq_source_candidates(moq_source_ranked_audio(catalog.audio));
	moq_source_renew(conn->audio_renditions, candidates, moq_source_audio_unchanged);
	if (candidates.empty()) {
		LOG_INFO("Catalog has no enabled audio rendition; video only");
		moq_source_clear_audio_locked(ctx);
		return;
	}
	moq_source_select_audio(ctx, conn);
}

static void moq_source_select_audio(struct moq_source *ctx, const std::shared_ptr<Connection> &conn)
{
	for (auto &[id, config, failed] : conn->audio_renditions) {
		if (moq_source_is_audio(conn->audio.get(), id, config) && conn->audio->identity == conn->identity) {
			conn->pending_audio.reset();
			return;
		}
		// Keep the in-flight setup: a metadata-only update must not restart it.
		if (moq_source_is_audio(conn->pending_audio.get(), id, config))
			return;
		if (failed)
			continue;

		// OBS's speaker layout is independent of the decoder's capabilities.
		auto layout = moq_source_audio_layout(config.channel_count);
		if (!layout) {
			LOG_ERROR("Unsupported audio channel count %u in rendition %s: OBS has no layout for it",
				  config.channel_count, id.c_str());
			failed = true;
			continue;
		}
		if (!ctx->sample_rate) {
			LOG_ERROR("OBS has no audio output to play into");
			break;
		}
		layout->sample_rate = ctx->sample_rate;

		LOG_INFO("Subscribing to audio track (%s, %u Hz, %u ch)", config.codec.c_str(), config.sample_rate,
			 config.channel_count);
		auto track = std::make_shared<Track>("Audio", id);
		track->identity = conn->identity;
		track->audio_config = config;
		track->audio_layout = *layout;
		conn->pending_audio = track;

		moq::AudioDecoderOutput output{};
		output.format = moq::AudioSampleFormat::f32_planar();
		output.sample_rate = layout->sample_rate;
		output.channels = layout->channels;
		// A live player joins the playout delay plus the warmup behind the live edge instead of
		// replaying the track's backlog. A switch's replacement reaches back over audio the
		// rendition it replaces already output, which it drops (see moq_source_on_audio_read).
		output.start = moq::DecodeStart::kLatest;
		// Follows the rendition's broadcast and track itself, like the video subscribe.
		track->call =
			moq::AudioConsumer::subscribe(conn->consumer, {id, config, std::move(output)})
				.then(ctx->worker.Executor(),
				      moq_source_track_current<moq::expected<std::shared_ptr<moq::AudioConsumer>>>(
					      ctx, conn, track, moq_source_on_audio_subscribed));
		return;
	}
	conn->pending_audio.reset();
}

// NOTE: Caller must hold ctx->mutex.
static void moq_source_clear_video_locked(struct moq_source *ctx)
{
	if (ctx->connection) {
		ctx->connection->pending_video.reset();
		ctx->connection->video.reset();
	}
}

// NOTE: Caller must hold ctx->mutex.
static void moq_source_disconnect_locked(struct moq_source *ctx)
{
	moq_source_clear_video_locked(ctx);
	moq_source_clear_audio_locked(ctx);

	// Dropping the connection cancels whatever it was waiting on, including a wait
	// for a broadcast that is never announced. A subscriber has nothing to drain, so
	// the session closes at once.
	if (ctx->connection && ctx->connection->session)
		ctx->connection->session->cancel(0);
	ctx->connection.reset();
}

// Blanks the video preview by outputting a NULL frame
static void moq_source_blank_video(struct moq_source *ctx)
{
	// Passing NULL to obs_source_output_video clears the current frame
	obs_source_output_video(ctx->source, NULL);
	LOG_DEBUG("Video preview blanked");
}

// NOTE: caller holds ctx->mutex.
static void moq_source_clear_audio_locked(struct moq_source *ctx)
{
	if (ctx->connection) {
		ctx->connection->pending_audio.reset();
		ctx->connection->audio.reset();
	}
}

// Registration function
void register_moq_source()
{
	struct obs_source_info info = {};
	info.id = "moq_source";
	info.type = OBS_SOURCE_TYPE_INPUT;
	info.output_flags = OBS_SOURCE_ASYNC_VIDEO | OBS_SOURCE_AUDIO | OBS_SOURCE_DO_NOT_DUPLICATE;
	info.get_name = [](void *) -> const char * {
		return "Moq Source (MoQ)";
	};
	info.create = moq_source_create;
	info.destroy = moq_source_destroy;
	info.update = moq_source_update;
	info.get_defaults = moq_source_get_defaults;
	info.get_properties = moq_source_properties;

	obs_register_source(&info);
}
