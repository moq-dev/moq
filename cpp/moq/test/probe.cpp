// Exercises the installed package end to end over a real QUIC session: connect, subscribe,
// read a frame through a future, a continuation, and (on C++20) a coroutine, cancel pending
// reads, and observe errors as returned values. Built with exceptions and RTTI disabled. With an
// argument, it commits one fault instead (see fault and truncated_bytes).

#include <moq/moq.hpp>

#include <chrono>
#include <climits>
#include <cmath>
#include <condition_variable>
#include <csignal>
#include <cstring>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <optional>
#include <string>
#include <variant>
#include <vector>

using namespace std::chrono_literals;

// Unlike assert, this survives a release build.
#define CHECK(expr)                                                                        \
    do {                                                                                   \
        if (!(expr)) {                                                                     \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #expr); \
            std::abort();                                                                  \
        }                                                                                  \
    } while (0)

namespace {

moq::SessionOrigins default_origins()
{
	return moq::default_origins();
}

moq::ServerConfig default_server_config()
{
	return moq::server_defaults(moq::ServerTls::kGenerate{{"localhost"}});
}

[[noreturn]] void fail(const char *what, const moq::Error &error)
{
	std::fprintf(stderr, "%s failed: %s\n", what, error.to_string().c_str());
	std::abort();
}

// Unwraps a result the probe expects to succeed.
template<typename T> T ok(moq::expected<T> result, const char *what)
{
	if (!result) {
		fail(what, result.error());
	}
	return std::move(*result);
}

void ok(moq::expected<void> result, const char *what)
{
	if (!result) {
		fail(what, result.error());
	}
}

std::vector<uint8_t> bytes(const std::string &text)
{
	return std::vector<uint8_t>(text.begin(), text.end());
}

// Blocks main until a continuation or coroutine on the executor thread reports back.
class Latch {
public:
	// Notifies under the lock: the waiter may destroy the latch as soon as it sees done_.
	void set()
	{
		std::lock_guard<std::mutex> guard(mutex_);
		done_ = true;
		ready_.notify_all();
	}

	bool wait_for(std::chrono::milliseconds timeout)
	{
		std::unique_lock<std::mutex> lock(mutex_);
		return ready_.wait_for(lock, timeout, [this] { return done_; });
	}

private:
	std::mutex mutex_;
	std::condition_variable ready_;
	bool done_ = false;
};

#ifdef MOQ_COROUTINES
// Just enough of a coroutine type to start one from main. It frees itself when it finishes,
// and main destroys one that is still suspended.
struct Coroutine {
	struct promise_type {
		Coroutine get_return_object() noexcept
		{
			return Coroutine{std::coroutine_handle<promise_type>::from_promise(*this)};
		}
		std::suspend_never initial_suspend() noexcept { return {}; }
		std::suspend_never final_suspend() noexcept { return {}; }
		void return_void() noexcept {}
		void unhandled_exception() noexcept { std::abort(); }
	};

	std::coroutine_handle<promise_type> handle;
};

Coroutine read_one(std::shared_ptr<moq::OrderedTrackConsumer> consumer, std::optional<moq::Frame> &out, Latch &done)
{
	auto frame = co_await consumer->read_frame();
	out = ok(std::move(frame), "co_await read_frame");
	done.set();
}
#endif

// Whether two scaled timestamps name the same instant at any scales; the probe's values are
// small enough that the cross products cannot overflow.
bool same_time(const moq::Timestamp &a, const moq::Timestamp &b)
{
	return a.scale && b.scale && a.value * *b.scale == b.value * *a.scale;
}

// A producer reports its current encoder, then no encoder after an unwatched write.
void video_settings()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "video broadcast");
	auto catalog = ok(moq::MediaCatalogProducer::init(broadcast), "video catalog");
	moq::VideoEncoderInput input{moq::VideoPixelFormat::rgba(), 64, 48, {30, 1}};
	input.color = moq::VideoColor{moq::VideoMatrix::kBt709, moq::VideoRange::kFull, moq::VideoPrimaries::kBt709,
				      moq::VideoTransfer::kBt709};
	moq::VideoEncoderOutput output{moq::VideoCodec::h264()};
	output.backend = moq::VideoBackend::kSoftware{};
	output.preset = moq::VideoPreset::kQuality;
	auto producer = ok(moq::VideoProducer::open(catalog, {input, output}).get(), "open video producer");
	CHECK(ok(producer->name(), "video backend") == "openh264");
	auto applied = ok(producer->applied(), "applied video settings");
	CHECK(applied && applied->preset == moq::VideoPreset::kBalanced);
	CHECK(!applied->controls.empty() && applied->cut && applied->frame_drops == moq::VideoFrameDrops::kAllowed);
	ok(producer->write({{0, 30}, std::vector<uint8_t>(64 * 48 * 4)}).get(), "unwatched write");
	CHECK(!ok(producer->name(), "idle backend"));
	CHECK(!ok(producer->applied(), "idle settings"));
	ok(producer->finish(std::nullopt).get(), "finish video");
	ok(broadcast->close(), "close video broadcast");
}

// A video consumer reports its estimated playout delay before and after a decoded frame.
void video_delay()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "video delay broadcast");
	auto catalog = ok(moq::MediaCatalogProducer::init(broadcast), "video delay catalog");
	moq::VideoEncoderInput input{moq::VideoPixelFormat::rgba(), 64, 48, {30, 1}};
	moq::VideoEncoderOutput output{moq::VideoCodec::h264()};
	output.backend = moq::VideoBackend::kSoftware{};
	auto producer =
		ok(moq::VideoProducer::open(catalog, {input, output, "delay"}).get(), "open video delay producer");
	auto source = ok(broadcast->consume(), "consume video delay broadcast");
	auto catalog_reader =
		ok(moq::MediaCatalogConsumer::subscribe(source, 0s).get(), "subscribe video delay catalog");
	auto snapshot = ok(catalog_reader->next().get(), "read video delay catalog");
	CHECK(snapshot && snapshot->video.size() == 1);
	moq::VideoDecoderOutput decoded{};
	decoded.backend = moq::VideoBackend::kSoftware{};
	CHECK(decoded.estimate);
	auto [id, rendition] = *snapshot->video.begin();
	auto consumer = ok(moq::VideoConsumer::subscribe(source, {id, rendition, decoded}).get(),
			   "subscribe video delay consumer");
	CHECK(consumer->delay() > 0ns);
	ok(producer->write({{0, 1000}, std::vector<uint8_t>(64 * 48 * 4, 0x80)}).get(), "write video delay frame");
	auto read = ok(consumer->next().get(), "read video delay frame");
	CHECK(read);
	CHECK(consumer->delay() > 0ns);
	consumer->cancel();
	ok(producer->finish(std::nullopt).get(), "finish video delay producer");
	ok(broadcast->close(), "close video delay broadcast");
}

// A datagram-only request reaches its own handler and demand.
void datagram_tracks()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "datagram broadcast");
	auto stream = ok(broadcast->publish_track("events", std::nullopt), "stream");
	auto requests = ok(broadcast->requests(), "requests");
	auto datagrams = ok(requests->datagrams(), "datagram requests");
	auto source = ok(broadcast->consume(), "broadcast consumer");
	auto consumer = ok(source->datagrams("events"), "datagram consumer");
	ok(consumer->set_priority(12), "priority update");
	auto request = ok(datagrams->requested().get(), "datagram request");
	CHECK(request != nullptr);
	CHECK(ok(request->name(), "request name") == "events");
	auto producer = ok(request->accept(std::nullopt), "accept datagrams");
	CHECK(ok(producer->priority(), "aggregate priority") == 12);
	CHECK(!ok(stream->demand(), "stream demand")->wanted());
	// A scale-less datagram track has no time: its key is the bare unscaled timestamp.
	ok(producer->write({moq::Timestamp{7, std::nullopt}, bytes("seven")}), "write datagram");
	auto received = ok(consumer->recv().get(), "receive datagram");
	CHECK(received && received->payload == bytes("seven"));
	CHECK(received->timestamp.value == 7 && !received->timestamp.scale);
	consumer->cancel();
	CHECK(!ok(producer->priority_changed(12).get(), "released demand"));
	ok(producer->finish(), "finish datagrams");
	datagrams->cancel();
	ok(broadcast->close(), "close datagram broadcast");
}

// Timestamps are exact records: a 90 kHz tick and a present zero read back as written, a
// scale-less track's unscaled group key reads back unscaled, and a record past the bounds is
// refused.
void timestamp_roundtrip()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "timestamp broadcast");
	moq::TrackInfo timed;
	timed.max_age = std::chrono::nanoseconds::zero();
	timed.timescale = 90000;
	auto track = ok(broadcast->publish_track("timed", timed), "publish timed track");
	auto consumer = ok(track->consume_ordered(std::nullopt), "consume timed track");
	for (uint64_t value : {0, 1}) {
		ok(track->write_frame({bytes("tick"), moq::Timestamp{value, 90000}}), "write tick");
		auto frame = ok(consumer->read_frame().get(), "read tick");
		CHECK(frame);
		CHECK(frame->timestamp.value == value && frame->timestamp.scale == uint64_t(90000));
	}
	for (const moq::Timestamp &invalid :
	     {moq::Timestamp{0, 0}, moq::Timestamp{0, uint64_t(1) << 62}, moq::Timestamp{uint64_t(1) << 61, 90000}}) {
		auto refused = track->write_frame({bytes("tick"), invalid});
		CHECK(!refused);
		CHECK(std::holds_alternative<moq::Error::kTimeOverflow>(refused.error().get_variant()));
	}

	auto taken = broadcast->publish_track("timed", timed);
	CHECK(!taken && std::holds_alternative<moq::Error::kDuplicate>(taken.error().get_variant()));
	auto unscaled = track->write_frame({bytes("tick"), moq::Timestamp{2, std::nullopt}});
	CHECK(!unscaled);
	CHECK(std::holds_alternative<moq::Error::kInvalid>(unscaled.error().get_variant()));

	auto untimed = ok(broadcast->publish_track("untimed", std::nullopt), "publish scale-less track");
	auto untimed_consumer = ok(untimed->consume_ordered(std::nullopt), "consume scale-less track");
	// An unscaled timestamp on a timed track is refused.
	CHECK(!track->write_frame({bytes("tick"), moq::Timestamp{2, std::nullopt}}));
	ok(untimed->write_frame({bytes("untimed"), moq::Timestamp{3, std::nullopt}}), "write unscaled");
	auto frame = ok(untimed_consumer->read_frame().get(), "read unscaled");
	CHECK(frame && frame->timestamp.value == 3 && !frame->timestamp.scale);
	ok(broadcast->close(), "close timestamp broadcast");
}

// Byte buffers cross the binding unchanged in both directions, whatever they hold and however long.
void byte_payloads()
{
	std::vector<uint8_t> all(256);
	for (size_t i = 0; i < all.size(); ++i) {
		all[i] = static_cast<uint8_t>(i);
	}
	// A 1080p RGBA frame. 251 is prime, so a shifted or repeated block never matches.
	std::vector<uint8_t> large(1920 * 1080 * 4);
	for (size_t i = 0; i < large.size(); ++i) {
		large[i] = static_cast<uint8_t>(i % 251);
	}

	auto broadcast = ok(moq::BroadcastProducer::init(), "bytes broadcast");
	auto track = ok(broadcast->publish_track("bytes", std::nullopt), "publish bytes track");
	auto consumer = ok(track->consume_ordered(std::nullopt), "consume bytes track");
	uint64_t key = 0;
	for (const std::vector<uint8_t> &payload :
	     {std::vector<uint8_t>{}, {0}, {1, 0, 2, 0}, {0xc3, 0xa9, 0xff, 0x80}, all, large}) {
		ok(track->write_frame({payload, moq::Timestamp{key++, std::nullopt}}), "write bytes");
		auto frame = ok(consumer->read_frame().get(), "read bytes");
		CHECK(frame && frame->payload == payload);
	}
	ok(broadcast->close(), "close bytes broadcast");
}

// Reads a buffer shorter than the length it declares, which must abort rather than return what is
// there. Exits 0 on that abort, which prints why.
int truncated_bytes()
{
	std::signal(SIGABRT, [](int) { std::_Exit(0); });
	std::vector<uint8_t> raw{0, 0, 0, 4, 1, 2, 3};
	RustBuffer buffer{};
	buffer.capacity = raw.size();
	buffer.len = raw.size();
	buffer.data = raw.data();
	uniffi::RustStream stream(&buffer);
	auto read = moq::uniffi::FfiConverterBytes::read(stream);
	std::fprintf(stderr, "read %zu of 4 bytes from a truncated buffer\n", read.size());
	return 1;
}

// A group finishes at its known end, and an end below its start is refused.
void group_finish_at()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "finish_at broadcast");
	auto track = ok(broadcast->publish_track("ends", std::nullopt), "publish ends track");
	auto at = [](uint64_t key) {
		return moq::Frame{bytes(""), moq::Timestamp{key, std::nullopt}};
	};
	ok(ok(track->append_group(at(10)), "append group 10")->finish_at(20), "finish group at 20");
	CHECK(!ok(track->append_group(at(30)), "append group 30")->finish_at(25));
	auto requests = ok(track->requests(), "fill requests");
	ok(track->finish(), "finish ends track");
	ok(broadcast->close(), "close finish_at broadcast");
	CHECK(!ok(requests->requested_fill().get(), "fill after close"));
}

// The catalog reserves the name of a finished rendition only while it retains it.
void finished_media()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "history broadcast");
	moq::AudioInit init{moq::AudioFormat::opus(),
			    {'O', 'p', 'u', 's', 'H', 'e', 'a', 'd', 1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0}};
	auto audio = [&](const char *name) {
		return moq::MediaTrackProducer::audio(broadcast, moq::MediaTarget::kNamed{name}, init);
	};
	auto first = ok(audio("first"), "first audio");
	ok(first->write_frame({{8, 0, 0}, {0, 1000}}), "first packet");
	ok(first->finish(std::nullopt), "finish first audio");
	CHECK(!audio("first"));
	auto later = ok(audio("later"), "later audio");
	ok(later->write_frame({{8, 0, 0}, {31000, 1000}}), "later packet");
	ok(later->finish(std::nullopt), "finish later audio");
	ok(audio("first"), "name released at eviction");
	ok(broadcast->close(), "close history broadcast");
}

// Video states no frame durations, so its track has an end only when the caller names one.
void finished_video()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "video history broadcast");
	auto ms = [](uint64_t value) {
		return moq::Timestamp{value, 1000};
	};
	// The rendition as a new viewer finds it, or nothing once it left the catalog.
	auto listed = [&](const char *name) -> std::optional<moq::Video> {
		auto consumer = ok(broadcast->consume(), "consume for the catalog");
		auto reader = ok(moq::MediaCatalogConsumer::subscribe(consumer, {}).get(), "subscribe catalog");
		auto catalog = ok(reader->next().get(), "read catalog");
		CHECK(catalog.has_value());
		auto found = catalog->video.find(name);
		return found == catalog->video.end() ? std::nullopt : std::optional<moq::Video>(found->second);
	};
	const std::vector<uint8_t> keyframe{0,    0,    0,    1,    0x67, 0x64, 0,    0x1f, 0xac, 0x24, 0x84, 1,
					    0x40, 0x16, 0xec, 4,    0x40, 0,    0,    3,    0,    0x40, 0,    0,
					    0x0c, 0x23, 0xc6, 0x0c, 0x92, 0,    0,    0,    1,    0x68, 0xee, 0x32,
					    0xc8, 0xb0, 0,    0,    0,    1,    0x65, 0x88, 0x84, 0x21};
	auto encoded = [&](const char *name, moq::Timestamp at) {
		moq::VideoInit init{moq::VideoFormat::h264(), {}};
		auto video = ok(moq::MediaTrackProducer::video(broadcast, moq::MediaTarget::kNamed{name}, init),
				"encoded video");
		ok(video->write_frame({keyframe, at}), "keyframe");
		return video;
	};

	auto known = encoded("known", ms(0));
	ok(known->finish(ms(40)), "finish at an end");
	CHECK(listed("known") && listed("known")->end == 40);
	CHECK(!known->finish(ms(40)));

	auto cut = encoded("cut", ms(0));
	ok(cut->cut(ms(40)), "cut at an end");
	ok(cut->finish(std::nullopt), "finish at the cut");
	CHECK(listed("cut") && listed("cut")->end == 40);

	auto unknown = encoded("unknown", ms(0));
	ok(unknown->finish(std::nullopt), "finish without an end");
	CHECK(listed("unknown") && !listed("unknown")->end);

	// An end the last frame reaches drops the track.
	CHECK(!encoded("refused", ms(40))->finish(ms(40)));
	CHECK(!listed("refused"));

	// Media past the age cutoff evicts the track with an end, and not the one without.
	ok(encoded("later", ms(31000))->finish(ms(31040)), "finish later video");
	CHECK(!listed("known"));
	CHECK(listed("unknown") && !listed("unknown")->end);

	// A raw track nobody watched published nothing, so with an end it leaves at once.
	auto catalog = ok(moq::MediaCatalogProducer::init(broadcast), "video catalog");
	moq::VideoEncoderInput input{moq::VideoPixelFormat::rgba(), 64, 48, {25, 1}};
	moq::VideoEncoderOutput output{moq::VideoCodec::h264()};
	output.backend = moq::VideoBackend::kSoftware{};
	for (bool with_end : {true, false}) {
		auto raw = ok(moq::VideoProducer::open(catalog, {input, output, "raw"}).get(), "open raw video");
		CHECK(listed("raw") && !listed("raw")->end);
		ok(raw->finish(with_end ? std::optional<moq::Timestamp>(ms(40)) : std::nullopt).get(),
		   "finish raw video");
		CHECK(listed("raw").has_value() == !with_end);
	}
	ok(broadcast->close(), "close video history broadcast");
}

// A refresh reads back as published, and the first subscriber of a track with no group asks
// for one.
void track_refresh()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "refresh broadcast");
	moq::TrackInfo info;
	info.max_age = std::chrono::nanoseconds::zero();
	info.refresh.ratio = 0;
	info.refresh.interval = std::chrono::milliseconds(500);
	auto track = ok(broadcast->publish_track("refresh", info), "publish refreshed track");
	auto demand = ok(track->demand(), "refresh demand");
	auto consumer = ok(track->consume(std::nullopt), "consume refreshed track");
	auto got = consumer->info();
	CHECK(got.refresh.ratio == uint32_t(0));
	CHECK(got.refresh.interval == std::chrono::nanoseconds(std::chrono::milliseconds(500)));
	ok(demand->refresh().get(), "refresh");
	// A track with no group has nothing more to send: its first is already asked for.
	ok(consumer->refresh().get(), "subscriber refresh");
	ok(broadcast->close(), "close refresh broadcast");
}

// Only the defaults carry moq-net's zero max delay, with no min; a bare record leaves both unset.
void subscription_defaults()
{
	auto defaults = moq::subscription_defaults();
	CHECK(!defaults.delay.min.has_value());
	CHECK(defaults.delay.max == std::chrono::nanoseconds::zero());
	CHECK(!moq::Subscription{}.delay.max.has_value());
}

// Exercise the installed audio publisher and consumer rather than only generated signatures.
void audio_roundtrip()
{
	auto broadcast = ok(moq::BroadcastProducer::init(), "audio broadcast");
	auto receiver = ok(broadcast->consume(), "audio receiver");
	auto catalog = ok(moq::MediaCatalogProducer::init(broadcast), "audio catalog producer");
	moq::AudioEncoderInput input{moq::AudioSampleFormat::f32(), 48000, 2};
	moq::AudioEncoderOutput output{};
	output.codec = moq::AudioCodec::opus();
	output.frame_duration = std::chrono::milliseconds(20);
	auto audio = ok(moq::AudioProducer::init(catalog, {input, output, "tone", nullptr}), "audio producer");
	moq::TrackInfo info;
	info.timescale = 1000;
	auto track = ok(broadcast->publish_track("status", info), "status track");
	auto status = ok(moq::JsonSnapshotProducer::init(broadcast, track, {}), "status producer");
	ok(catalog->set_section("app", "42"), "application section");
	auto catalogs = ok(moq::MediaCatalogConsumer::subscribe(receiver, {}).get(), "audio catalog consumer");
	auto snapshot = ok(catalogs->next().get(), "audio catalog");
	CHECK(snapshot.has_value());
	CHECK(snapshot->standard_sections.size() == 2);
	CHECK(snapshot->standard_sections.at("sync").find("\"clock\"") != std::string::npos);
	CHECK(snapshot->standard_sections.at("json") == R"({"tracks":{"status":{"mode":"snapshot"}}})");
	CHECK(snapshot->sections.size() == 1 && snapshot->sections.at("app") == "42");
	for (const auto &[name, value] : snapshot->sections) {
		ok(catalog->set_section(name, value), "republish application section");
	}
	moq::AudioDecoderOutput decoded{};
	decoded.format = moq::AudioSampleFormat::f32();
	CHECK(decoded.format->name() == "f32");
	CHECK(decoded.format->eq(input.format));
	// The track's whole max age: reading starts only after finish, and the budget ages
	// groups by wall clock, so a stalled host would otherwise skip the start.
	decoded.delay = moq::Delay{std::chrono::seconds(0), std::chrono::seconds(30)};
	auto consumer = ok(moq::AudioConsumer::subscribe(receiver, {"tone", snapshot->audio.at("tone"), decoded}).get(),
			   "audio consumer");
	CHECK(consumer->sample_rate() == 48000);
	CHECK(consumer->channels() == 2);
	for (size_t packet = 0; packet < 8; packet++) {
		std::vector<uint8_t> data(960 * 2 * sizeof(float));
		for (size_t sample = 0; sample < 960; sample++) {
			for (size_t channel = 0; channel < 2; channel++) {
				float value =
					0.4f * std::sin(2.0 * 3.141592653589793 * (channel == 0 ? 400.0 : 1000.0) *
							(packet * 960 + sample) / 48000.0);
				std::memcpy(data.data() + (sample * 2 + channel) * sizeof(float), &value,
					    sizeof(value));
			}
		}
		ok(audio->write({{250000 + packet * 20000, 1000000}, data}), "write audio");
	}
	ok(audio->finish(), "finish audio");
	size_t frames = 0;
	double real[2][2] = {}, imag[2][2] = {};
	for (;;) {
		auto read = ok(consumer->next().get(), "decoded audio");
		if (!read)
			break;
		CHECK(!std::holds_alternative<moq::AudioRead::kGap>(read->get_variant()));
		// The finish ends the encoder where its eight 20 ms frames stop.
		if (const auto *end = std::get_if<moq::AudioRead::kEnd>(&read->get_variant())) {
			CHECK(same_time(end->end, {250000 + 8 * 20000, 1000000}));
			continue;
		}
		const auto *variant = std::get_if<moq::AudioRead::kFrame>(&read->get_variant());
		CHECK(variant != nullptr);

		const auto *next = &variant->frame;

		CHECK(same_time(next->timestamp, {250 * 48000 + frames * 1000, 48000000}));
		CHECK(next->data.size() % (2 * sizeof(float)) == 0);
		for (size_t sample = 0; sample < next->data.size() / (2 * sizeof(float)); sample++) {
			for (size_t channel = 0; channel < 2; channel++) {
				float value;
				std::memcpy(&value, next->data.data() + (sample * 2 + channel) * sizeof(float),
					    sizeof(value));
				for (size_t tone = 0; tone < 2; tone++) {
					double phase = 2.0 * 3.141592653589793 * (tone == 0 ? 400.0 : 1000.0) *
						       (frames + sample) / 48000.0;
					real[channel][tone] += value * std::cos(phase);
					imag[channel][tone] += value * std::sin(phase);
				}
			}
		}
		frames += next->data.size() / (2 * sizeof(float));
	}
	CHECK(frames == 8 * 960);
	for (size_t channel = 0; channel < 2; channel++) {
		auto power = [&](size_t tone) {
			return real[channel][tone] * real[channel][tone] + imag[channel][tone] * imag[channel][tone];
		};
		CHECK(power(channel) > power(1 - channel));
	}
	CHECK(!audio->write({{0, 1000000}, std::vector<uint8_t>(8)}));
	ok(broadcast->close(), "close audio broadcast");
}

// Over moq-lite-06, whose wire carries no identity, the session mints the announced one.
// Passed back as is, it pins request and follow; its text, parsed, names another identity.
void minted_identity()
{
	CHECK(std::holds_alternative<moq::ClientTrust::kSystem>(moq::default_client_tls().trust.get_variant()));
	CHECK(!std::get<moq::WebSocketConfig::kEnabled>(moq::default_websocket().get_variant()).delay);
	CHECK(std::holds_alternative<moq::Error::kInvalidIdentity>(moq::Identity::parse("").error().get_variant()));

	auto origin = moq::OriginProducer::init({});
	auto route = ok(origin->route("live", {}), "minted route");

	moq::ServerConfig server_config = default_server_config();
	server_config.bind = "127.0.0.1:0";
	server_config.versions = {"moq-lite-06"};
	server_config.origins = moq::SessionOrigins(moq::SessionOrigins::kSeparate{origin, nullptr});
	auto server = ok(moq::Server::listen(server_config).get(), "lite-06 listen");
	auto addr = server->local_addr();

	auto client_config = moq::client_defaults();
	client_config.tls.trust = moq::ClientTrust::kInsecure{};
	client_config.versions = server_config.versions;
	client_config.implementation = moq::IMPLEMENTATION;
	auto client = ok(moq::Client::init(client_config), "lite-06 client init");
	auto accepting = server->accept();
	auto connecting = client->connect("https://" + addr);
	auto request = ok(accepting.get(), "lite-06 accept");
	CHECK(request != nullptr);
	// Connect resolves only once the server accepts, so accept before waiting on it.
	auto serving = request->accept(moq::SessionOrigins(moq::SessionOrigins::kSeparate{nullptr, nullptr}));
	auto session = ok(connecting.get(), "lite-06 connect");
	auto served = ok(serving.get(), "lite-06 request accept");

	auto consumer = session->consume();
	auto announced = ok(consumer->announced({}), "announced");
	auto event = ok(announced->next().get(), "announce event");
	CHECK(event);
	const auto *present = std::get_if<moq::AnnounceEvent::kPresent>(&event->get_variant());
	CHECK(present != nullptr);
	auto minted = present->announce.route.identity;
	CHECK(minted->is_minted());

	ok(consumer->request("live", minted).get(), "request the minted identity");
	auto following = ok(consumer->follow("live", minted), "follow the minted identity");
	CHECK(ok(following->available().get(), "available the minted identity"));

	// A shared_ptr's == compares handles, so the generated eq() compares identities.
	auto named = ok(moq::Identity::parse(minted->text()), "parse the minted text");
	CHECK(!named->is_minted());
	CHECK(named->to_string() == minted->to_string());
	CHECK(!named->eq(minted));
	auto refused = consumer->request("live", named).get();
	CHECK(!refused);
	CHECK(std::holds_alternative<moq::Error::kProtocol>(refused.error().get_variant()));

	following->cancel();
	announced->cancel();
	session->cancel(0);
	served->cancel(0);
	server->cancel();
	route->cancel();
}

// Negative controls for `just cpp sanitize`: each mode commits one fault that one sanitizer
// reports, and exits 0 if none does, so a lane that stopped instrumenting fails instead of passing.
int fault(int argc, const char *mode)
{
	if (std::strcmp(mode, "leak") == 0) {
		// A handle the caller never releases.
		auto *volatile leaked = new auto(moq::OriginProducer::init({}));
		leaked = nullptr;
		(void)leaked;
		return 0;
	}
	if (std::strcmp(mode, "overflow") == 0) {
		auto *volatile buffer = new char[8]();
		// argc (2) keeps the index, one past the end, opaque to the compiler.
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
	std::fprintf(stderr, "unknown fault: %s\n", mode);
	return 2;
}

} // namespace

int main(int argc, char **argv)
{
	if (argc > 1 && std::strcmp(argv[1], "truncated-bytes") == 0) {
		return truncated_bytes();
	}
	if (argc > 1) {
		return fault(argc, argv[1]);
	}
	timestamp_roundtrip();
	byte_payloads();
	finished_media();
	finished_video();
	group_finish_at();
	track_refresh();
	datagram_tracks();
	subscription_defaults();
	audio_roundtrip();
	video_settings();
	video_delay();
	minted_identity();
	auto timebase_owner = ok(moq::BroadcastProducer::init(), "timebase owner");
	auto timebase_other = ok(moq::BroadcastProducer::init(), "timebase other");
	auto timebase = ok(moq::MediaTimebase::init(timebase_owner), "timebase");
	auto foreign = moq::MediaContainerProducer::init(timebase_other, {moq::ContainerFormat::fmp4(), {}, timebase});
	CHECK(!foreign);
	CHECK(std::holds_alternative<moq::Error::kCodec>(foreign.error().get_variant()));
	ok(timebase_owner->close(), "close timebase owner");
	CHECK(!moq::MediaTimebase::init(timebase_owner));
	ok(timebase_other->close(), "close timebase other");

	// A finished catalog leaves the broadcast up, still serving its finished tracks, until it closes.
	auto finished = ok(moq::BroadcastProducer::init(), "finished broadcast");
	auto finished_catalog = ok(moq::MediaCatalogProducer::init(finished), "finished catalog");
	ok(ok(finished->publish_track("status", {}), "publish track")->finish(), "finish track");
	ok(finished_catalog->finish(), "catalog finish");
	ok(finished->consume(), "consume a finished broadcast");
	ok(finished->close(), "close finished broadcast");
	CHECK(!finished_catalog->finish());

	// Publisher: a server whose origin serves one broadcast with one track. The route is
	// hidden until its track exists.
	auto origin = moq::OriginProducer::init({});
	moq::RouteOptions hidden;
	hidden.hidden = true;
	auto stable = ok(moq::Identity::parse("probe"), "parse probe identity");
	hidden.identity = moq::StableIdentity{stable, 1};
	auto route = ok(origin->route("probe", hidden), "route");
	CHECK(route->identity()->eq(stable));
	auto broadcast = route->broadcast();
	moq::TrackInfo info;
	info.max_age = std::chrono::nanoseconds::zero();
	info.timescale = 1000000;
	auto track = ok(broadcast->publish_track("data", info), "publish_track");
	ok(route->announce(), "announce");

	// A route whose broadcast closed can no longer announce.
	auto stale = ok(origin->route("stale", {}), "route");
	ok(stale->broadcast()->close(), "close stale broadcast");
	auto reannounced = stale->announce();
	CHECK(!reannounced);
	CHECK(std::holds_alternative<moq::Error::kClosed>(reannounced.error().get_variant()));

	moq::ServerConfig server_config = default_server_config();
	server_config.bind = "127.0.0.1:0";
	server_config.versions = {"moq-lite-07"};
	server_config.origins = moq::SessionOrigins(moq::SessionOrigins::kSeparate{origin, nullptr});
	auto server = ok(moq::Server::listen(server_config).get(), "listen");
	auto addr = server->local_addr();

	// Both halves of the handshake are futures, so they run concurrently while this
	// thread blocks on one at a time.
	auto client_config = moq::client_defaults();
	client_config.tls.trust = moq::ClientTrust::kInsecure{};
	client_config.versions = server_config.versions;
	client_config.tokens = {"setup"};
	client_config.implementation = moq::IMPLEMENTATION;
	auto client = ok(moq::Client::init(client_config), "client init");
	auto accepting = server->accept();
	auto connecting = client->connect("https://" + addr);
	auto request = ok(accepting.get(), "accept");
	CHECK(request != nullptr);
	// The package names itself ahead of moq-ffi, so a server can tell bindings apart.
	auto implementation = request->peer_implementation();
	CHECK(implementation && implementation->rfind("moq-cpp/", 0) == 0);
	// Connect resolves only once the server accepts, so accept before waiting on it.
	auto serving = request->accept(default_origins());
	auto session = ok(connecting.get(), "connect");
	auto served = ok(serving.get(), "request accept");
	CHECK(session->transport() == moq::Transport::kWebTransport);
	CHECK(served->transport() == moq::Transport::kWebTransport);

	auto tokens = session->tokens();
	CHECK(tokens);
	auto empty = tokens->watch("");
	CHECK(!empty && std::holds_alternative<moq::Error::kConfig>(empty.error().get_variant()));
	auto setup = ok(tokens->watch("setup"), "watch setup");
	auto extra = ok(tokens->watch("extra"), "watch extra");
	auto late = ok(tokens->watch("extra"), "watch late");
	auto initial_status = extra->status();
	CHECK(std::holds_alternative<moq::TokenVerdict::kPending>(initial_status.verdict.get_variant()) &&
	      !initial_status.grant);
	ok(tokens->set({"setup", "extra"}), "set tokens");
	auto denied = ok(extra->changed().get(), "extra verdict");
	const auto *reason = std::get_if<moq::TokenVerdict::kRefused>(&denied.verdict.get_variant());
	CHECK(reason && std::holds_alternative<moq::Error::kUnsupported>(reason->error.get_variant()) && !denied.grant);
	setup->cancel();
	auto cancelled = setup->changed().get();
	CHECK(!cancelled && std::holds_alternative<moq::Error::kCancelled>(cancelled.error().get_variant()));
	auto granted = setup->status();
	CHECK(std::holds_alternative<moq::TokenVerdict::kGranted>(granted.verdict.get_variant()) && granted.grant);

	// Subscriber: resolve the announced broadcast and subscribe to its track.
	auto announced = ok(session->consume()->follow("probe", nullptr), "follow");
	// The first available() is never offline.
	auto remote = ok(announced->available().get(), "available");
	CHECK(remote);
	auto consumer = ok(remote->subscribe_track_ordered("data", std::nullopt).get(), "subscribe_track_ordered");

	// Cancel a read that has nothing to deliver yet.
	auto pending = consumer->read_frame();
	CHECK(pending.wait_for(0ms) == std::future_status::timeout);
	CHECK(pending.valid());
	pending.cancel();
	CHECK(!pending.valid());

	// A move takes the state, so the source is invalid and the destination is not.
	{
		auto source = consumer->read_frame();
		CHECK(source.valid());
		auto destination = std::move(source);
		CHECK(!source.valid());
		CHECK(destination.valid());
	}

	// The consumer survives the cancelled read and delivers the next frame.
	auto reading = consumer->read_frame();
	ok(track->write_frame({bytes("hello"), moq::Timestamp{1000, 1000000}}), "write_frame");
	auto frame = ok(reading.get(), "read_frame");
	// get() consumed the state.
	CHECK(!reading.valid());
	CHECK(frame.has_value());
	CHECK(frame->payload == bytes("hello"));
	// Lite-07 carries both the Implementation parameter and frame timestamps.
	CHECK(same_time(frame->timestamp, {1000, 1000000}));

	// A continuation receives the next frame on the executor.
	{
		Latch done;
		std::optional<moq::Frame> received;
		auto reading_next = consumer->read_frame();
		auto continuation =
			std::move(reading_next)
				.then(moq::inline_executor, [&](moq::expected<std::optional<moq::Frame>> result) {
					received = ok(std::move(result), "then read_frame");
					done.set();
				});
		// then() took the future's state.
		CHECK(!reading_next.valid());
		ok(track->write_frame({bytes("then"), moq::Timestamp{2000, 1000000}}), "write_frame");
		CHECK(done.wait_for(5s));
		CHECK(received && received->payload == bytes("then"));
	}

#ifdef MOQ_COROUTINES
	// Destroying a coroutine suspended on a read cancels the read, and it never resumes.
	{
		Latch done;
		std::optional<moq::Frame> received;
		auto abandoned = read_one(consumer, received, done);
		CHECK(!done.wait_for(0ms));
		abandoned.handle.destroy();
	}

	// A coroutine resumes with the next frame.
	{
		Latch done;
		std::optional<moq::Frame> received;
		auto reader = read_one(consumer, received, done);
		ok(track->write_frame({bytes("co_await"), moq::Timestamp{3000, 1000000}}), "write_frame");
		CHECK(done.wait_for(5s));
		CHECK(received && received->payload == bytes("co_await"));
		(void)reader;
	}
#endif

	// An async error arrives through the future as a returned value too: this track
	// finished, so reading past its end reports it.
	ok(track->finish(), "track finish");
	auto ended = consumer->read_frame().get();
	CHECK(ended && !ended->has_value());

	auto closed = ok(moq::Client::init(moq::client_defaults()), "client init");
	closed->cancel();
	auto refused = closed->connect("https://" + addr).get();
	CHECK(!refused);
	CHECK(std::holds_alternative<moq::Error::kCancelled>(refused.error().get_variant()));

	ok(broadcast->close(), "broadcast close");
	auto delayed = ok(late->changed().get(), "late verdict");
	CHECK(std::holds_alternative<moq::TokenVerdict::kRefused>(delayed.verdict.get_variant()));
	session->cancel(0);
	auto shutdown = late->changed().get();
	CHECK(!shutdown && std::holds_alternative<moq::Error::kClosed>(shutdown.error().get_variant()));
	served->cancel(0);
	server->cancel();

	// Stop the runtime and the executor before the process tears down. The handles above
	// stay safe to drop afterwards.
	moq::shutdown();

#ifdef MOQ_COROUTINES
	std::printf("probe: ok (with coroutines)\n");
#else
	std::printf("probe: ok\n");
#endif
	return 0;
}
