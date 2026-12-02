// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Kernel QUIC (IPPROTO_QUIC) half of the kernel QUIC vs kuic benchmark; README.md is the spec.

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <gnutls/gnutls.h>
#include <getopt.h>
#include <inttypes.h>
#include <netdb.h>
#include <netinet/quic.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define ALPN "kq-bench"
#define HEADER 32
#define MAX_FRAME (64u << 20)
#define MAX_STREAMS 1000
#define STREAM_WINDOW (16ull << 20)
#define CONN_WINDOW (64ull << 20)
#define SEND_BUFFER 10000000
#define DRAIN_NS (5ull * 1000000000ull)
// How often a blocked send or receive wakes to check for shutdown.
#define POLL_MS 50

static void die(const char *fmt, ...)
{
	va_list ap;

	va_start(ap, fmt);
	fprintf(stderr, "kquic: ");
	vfprintf(stderr, fmt, ap);
	fprintf(stderr, "\n");
	va_end(ap);
	exit(1);
}

static uint64_t now_ns(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}

static void sleep_until(uint64_t deadline)
{
	struct timespec t = {
		.tv_sec = (time_t)(deadline / 1000000000ull),
		.tv_nsec = (long)(deadline % 1000000000ull),
	};

	while (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, NULL) == EINTR)
		;
}

static void put_u32(uint8_t *p, uint32_t v)
{
	for (int i = 0; i < 4; i++)
		p[i] = (uint8_t)(v >> (8 * i));
}

static void put_u64(uint8_t *p, uint64_t v)
{
	for (int i = 0; i < 8; i++)
		p[i] = (uint8_t)(v >> (8 * i));
}

static uint32_t get_u32(const uint8_t *p)
{
	uint32_t v = 0;

	for (int i = 0; i < 4; i++)
		v |= (uint32_t)p[i] << (8 * i);
	return v;
}

static uint64_t get_u64(const uint8_t *p)
{
	uint64_t v = 0;

	for (int i = 0; i < 8; i++)
		v |= (uint64_t)p[i] << (8 * i);
	return v;
}

struct options {
	bool server;
	const char *addr;
	const char *cert;
	const char *key;
	const char *ca;
	const char *out;
	uint8_t cc;
	double duration;
	bool bulk;
	uint32_t frame_size;
	uint32_t fps;
	uint64_t bitrate;
	uint32_t gop;
	uint32_t keyframe_ratio;
	uint64_t reset_after_ns;
};

static void usage(void)
{
	fprintf(stderr,
		"usage: kquic server --listen ADDR --cert PEM --key PEM --cc ALGO --out CSV\n"
		"       kquic client --connect ADDR --ca PEM --cc ALGO --out CSV --duration SECS\n"
		"             (--bulk --frame-size BYTES | --fps N --bitrate BPS --gop FRAMES --keyframe-ratio R)\n"
		"             [--priority equal] [--reset-after MS]\n");
	exit(1);
}

static uint64_t parse_u64(const char *name, const char *s)
{
	char *end;
	unsigned long long v;

	errno = 0;
	v = strtoull(s, &end, 10);
	if (errno || end == s || *end)
		die("--%s: not an integer: %s", name, s);
	return v;
}

static void parse_options(int argc, char *argv[], struct options *o)
{
	static const struct option longopts[] = {
		{ "listen", required_argument, NULL, 'l' },
		{ "connect", required_argument, NULL, 'c' },
		{ "cert", required_argument, NULL, 'C' },
		{ "key", required_argument, NULL, 'K' },
		{ "ca", required_argument, NULL, 'A' },
		{ "out", required_argument, NULL, 'o' },
		{ "cc", required_argument, NULL, 'g' },
		{ "duration", required_argument, NULL, 'd' },
		{ "bulk", no_argument, NULL, 'b' },
		{ "frame-size", required_argument, NULL, 's' },
		{ "fps", required_argument, NULL, 'f' },
		{ "bitrate", required_argument, NULL, 'r' },
		{ "gop", required_argument, NULL, 'G' },
		{ "keyframe-ratio", required_argument, NULL, 'k' },
		{ "priority", required_argument, NULL, 'p' },
		{ "reset-after", required_argument, NULL, 'R' },
		{ 0 },
	};
	const char *cc = NULL;
	char *end;
	int c;

	if (argc < 2)
		usage();
	if (!strcmp(argv[1], "server"))
		o->server = true;
	else if (strcmp(argv[1], "client"))
		usage();

	optind = 2;
	while ((c = getopt_long(argc, argv, "", longopts, NULL)) != -1) {
		switch (c) {
		case 'l':
			if (!o->server)
				die("--listen is for the server");
			o->addr = optarg;
			break;
		case 'c':
			if (o->server)
				die("--connect is for the client");
			o->addr = optarg;
			break;
		case 'C': o->cert = optarg; break;
		case 'K': o->key = optarg; break;
		case 'A': o->ca = optarg; break;
		case 'o': o->out = optarg; break;
		case 'g': cc = optarg; break;
		case 'd':
			o->duration = strtod(optarg, &end);
			if (*end || o->duration <= 0)
				die("--duration: not a positive number: %s", optarg);
			break;
		case 'b': o->bulk = true; break;
		case 's': o->frame_size = (uint32_t)parse_u64("frame-size", optarg); break;
		case 'f': o->fps = (uint32_t)parse_u64("fps", optarg); break;
		case 'r': o->bitrate = parse_u64("bitrate", optarg); break;
		case 'G': o->gop = (uint32_t)parse_u64("gop", optarg); break;
		case 'k': o->keyframe_ratio = (uint32_t)parse_u64("keyframe-ratio", optarg); break;
		case 'p':
			// Kernel QUIC sends stream data in write order and has no priority API.
			if (strcmp(optarg, "equal"))
				die("--priority %s: kernel QUIC has no stream priorities", optarg);
			break;
		case 'R': o->reset_after_ns = parse_u64("reset-after", optarg) * 1000000ull; break;
		default: usage();
		}
	}
	if (optind != argc)
		usage();

	if (!cc)
		die("--cc is required");
	if (!strcmp(cc, "reno"))
		o->cc = QUIC_CONG_ALG_RENO;
	else if (!strcmp(cc, "cubic"))
		o->cc = QUIC_CONG_ALG_CUBIC;
	else
		die("--cc %s: kernel QUIC supports reno and cubic", cc);

	if (!o->addr || !o->out)
		die("--%s and --out are required", o->server ? "listen" : "connect");
	if (o->server) {
		if (!o->cert || !o->key)
			die("the server needs --cert and --key");
		return;
	}
	if (!o->ca)
		die("the client needs --ca");
	if (!o->duration)
		die("the client needs --duration");
	if (o->bulk) {
		if (o->frame_size < HEADER || o->frame_size > MAX_FRAME)
			die("--frame-size must be between %d and %u", HEADER, MAX_FRAME);
		if (o->fps || o->bitrate || o->gop || o->keyframe_ratio)
			die("--bulk takes no media flags");
		return;
	}
	if (o->frame_size)
		die("--frame-size is for --bulk");
	if (!o->fps || !o->bitrate || !o->gop || !o->keyframe_ratio)
		die("media mode needs --fps, --bitrate, --gop and --keyframe-ratio");
}

static void parse_addr(const char *s, struct sockaddr_storage *sa, socklen_t *len)
{
	char host[256];
	const char *colon = strrchr(s, ':');
	struct addrinfo hints = { .ai_socktype = SOCK_DGRAM, .ai_flags = AI_NUMERICHOST };
	struct addrinfo *res;
	size_t hlen;

	if (!colon)
		die("address needs a port: %s", s);
	hlen = (size_t)(colon - s);
	if (hlen && s[0] == '[' && s[hlen - 1] == ']') {
		s++;
		hlen -= 2;
	}
	if (hlen >= sizeof(host))
		die("address too long: %s", s);
	memcpy(host, s, hlen);
	host[hlen] = 0;
	if (getaddrinfo(host, colon + 1, &hints, &res))
		die("not a numeric address: %s", s);
	memcpy(sa, res->ai_addr, res->ai_addrlen);
	*len = res->ai_addrlen;
	freeaddrinfo(res);
}

static void set_timeouts(int fd)
{
	struct timeval tv = { .tv_usec = POLL_MS * 1000 };

	if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv)) ||
	    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)))
		die("setsockopt timeouts: %s", strerror(errno));
}

// Applies the flow-control limits and congestion controller the spec fixes for both stacks.
static int quic_socket(const struct options *o, int family)
{
	struct quic_transport_param param = {
		.max_idle_timeout = 30 * 1000000,
		.max_data = CONN_WINDOW,
		.max_stream_data_bidi_local = STREAM_WINDOW,
		.max_stream_data_bidi_remote = STREAM_WINDOW,
		.max_stream_data_uni = STREAM_WINDOW,
		.max_streams_uni = MAX_STREAMS,
	};
	struct quic_config config = {
		.congestion_control_algo = o->cc,
		// Each write is a whole frame; never hold one back to coalesce (Nagle).
		.stream_data_nodelay = 1,
	};
	int fd = socket(family, SOCK_DGRAM, IPPROTO_QUIC);

	// Buffer what the windows grant: a receive buffer smaller than the connection window
	// drops data the peer was allowed to send. The send buffer matches kuic's send window.
	int rcvbuf = (int)CONN_WINDOW, sndbuf = SEND_BUFFER;

	if (fd < 0)
		die("socket(IPPROTO_QUIC): %s (is the quic module loaded?)", strerror(errno));
	if (setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &rcvbuf, sizeof(rcvbuf)) ||
	    setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)))
		die("setsockopt buffers: %s", strerror(errno));
	if (setsockopt(fd, SOL_QUIC, QUIC_SOCKOPT_TRANSPORT_PARAM, &param, sizeof(param)))
		die("setsockopt transport params: %s", strerror(errno));
	// Reno is 0, which the kernel reads as "unchanged"; it is also the default.
	if (setsockopt(fd, SOL_QUIC, QUIC_SOCKOPT_CONFIG, &config, sizeof(config)))
		die("setsockopt config: %s", strerror(errno));
	return fd;
}

// libquic's quic_client_handshake never verifies the server, so build the session here and
// require a certificate for "localhost" chaining to --ca.
static void client_handshake(int fd, const char *ca)
{
	gnutls_certificate_credentials_t cred;
	gnutls_session_t session;
	int ret;

	if (gnutls_certificate_allocate_credentials(&cred))
		die("gnutls credentials");
	ret = gnutls_certificate_set_x509_trust_file(cred, ca, GNUTLS_X509_FMT_PEM);
	if (ret <= 0)
		die("--ca %s: no certificates loaded: %s", ca, ret ? gnutls_strerror(ret) : "empty");
	if (gnutls_init(&session, GNUTLS_CLIENT) ||
	    gnutls_credentials_set(session, GNUTLS_CRD_CERTIFICATE, cred) ||
	    gnutls_priority_set_direct(session, QUIC_PRIORITY, NULL) ||
	    gnutls_server_name_set(session, GNUTLS_NAME_DNS, "localhost", strlen("localhost")) ||
	    quic_session_set_alpn(session, ALPN, strlen(ALPN)))
		die("gnutls session setup");
	gnutls_session_set_verify_cert(session, "localhost", 0);
	gnutls_transport_set_int(session, fd);
	ret = quic_handshake(session);
	if (ret)
		die("client handshake failed: %s", gnutls_strerror(ret));
	gnutls_deinit(session);
	gnutls_certificate_free_credentials(cred);
}

static void check_cc(int fd, uint8_t want)
{
	struct quic_config config = {};
	socklen_t len = sizeof(config);

	if (getsockopt(fd, SOL_QUIC, QUIC_SOCKOPT_CONFIG, &config, &len))
		die("getsockopt config: %s", strerror(errno));
	if (config.congestion_control_algo != want)
		die("congestion controller is %u, wanted %u", config.congestion_control_algo, want);
}

/* Server: receives every stream, stamps each frame when its last byte arrives. */

struct parse {
	uint8_t header[HEADER];
	uint32_t have;      // header bytes buffered
	uint32_t remaining; // body bytes left in the current frame
	uint32_t size;
	uint64_t group, frame, capture_ns;
};

struct row {
	uint64_t group, frame, capture_ns, recv_ns;
	uint32_t size;
};

struct rows {
	struct row *v;
	size_t len, cap;
};

static void rows_push(struct rows *r, struct row row)
{
	if (r->len == r->cap) {
		r->cap = r->cap ? r->cap * 2 : 4096;
		r->v = realloc(r->v, r->cap * sizeof(*r->v));
		if (!r->v)
			die("out of memory");
	}
	r->v[r->len++] = row;
}

static void consume(struct parse *p, const uint8_t *data, size_t len, struct rows *rows)
{
	while (len) {
		if (p->have < HEADER) {
			size_t n = HEADER - p->have < len ? HEADER - p->have : len;

			memcpy(p->header + p->have, data, n);
			p->have += (uint32_t)n;
			data += n;
			len -= n;
			if (p->have < HEADER)
				return;
			p->size = get_u32(p->header);
			if (p->size < HEADER || p->size > MAX_FRAME)
				die("frame size %u out of range", p->size);
			p->group = get_u64(p->header + 8);
			p->frame = get_u64(p->header + 16);
			p->capture_ns = get_u64(p->header + 24);
			p->remaining = p->size - HEADER;
		} else {
			size_t n = p->remaining < len ? p->remaining : len;

			p->remaining -= (uint32_t)n;
			data += n;
			len -= n;
		}
		if (p->remaining)
			continue;
		rows_push(rows, (struct row){
			.group = p->group,
			.frame = p->frame,
			.size = p->size,
			.capture_ns = p->capture_ns,
			.recv_ns = now_ns(),
		});
		p->have = 0;
	}
}

static int run_server(const struct options *o)
{
	static uint8_t buf[1 << 16];
	struct sockaddr_storage la;
	struct parse *parse;
	struct rows rows = {};
	uint64_t bytes = 0, first = 0, last = 0;
	socklen_t len;
	int lfd, fd;
	FILE *out;

	parse = calloc(MAX_STREAMS, sizeof(*parse));
	if (!parse)
		die("out of memory");

	parse_addr(o->addr, &la, &len);
	lfd = quic_socket(o, la.ss_family);
	if (setsockopt(lfd, SOL_QUIC, QUIC_SOCKOPT_ALPN, ALPN, strlen(ALPN)))
		die("setsockopt alpn: %s", strerror(errno));
	if (bind(lfd, (struct sockaddr *)&la, len))
		die("bind %s: %s", o->addr, strerror(errno));
	if (listen(lfd, 1))
		die("listen: %s", strerror(errno));
	fprintf(stderr, "kquic: listening on %s\n", o->addr);

	fd = accept(lfd, NULL, NULL);
	if (fd < 0)
		die("accept: %s", strerror(errno));
	if (quic_server_handshake(fd, o->key, o->cert, ALPN))
		die("server handshake failed");
	close(lfd);

	for (;;) {
		uint32_t flags = 0;
		int64_t sid = 0;
		ssize_t n = quic_recvmsg(fd, buf, sizeof(buf), &sid, &flags);
		uint64_t idx;

		if (n < 0) {
			// The client's CONNECTION_CLOSE ends the run.
			if (errno == ENOTCONN)
				break;
			die("recvmsg: %s", strerror(errno));
		}
		if (flags & MSG_QUIC_NOTIFICATION)
			continue;
		if (flags & MSG_QUIC_DATAGRAM)
			die("unexpected datagram");
		// Client-initiated unidirectional streams are 2, 6, 10, ...
		if ((sid & QUIC_STREAM_TYPE_MASK) != QUIC_STREAM_TYPE_UNI_MASK)
			die("unexpected stream %" PRId64, sid);
		idx = (uint64_t)sid >> 2;
		if (idx >= MAX_STREAMS)
			die("stream %" PRId64 " beyond the stream limit", sid);
		if (n) {
			if (!first)
				first = now_ns();
			last = now_ns();
			bytes += (uint64_t)n;
		}
		consume(&parse[idx], buf, (size_t)n, &rows);
	}
	close(fd);

	out = fopen(o->out, "w");
	if (!out)
		die("open %s: %s", o->out, strerror(errno));
	fprintf(out, "group,frame,size,capture_ns,recv_ns\n");
	for (size_t i = 0; i < rows.len; i++)
		fprintf(out, "%" PRIu64 ",%" PRIu64 ",%u,%" PRIu64 ",%" PRIu64 "\n",
			rows.v[i].group, rows.v[i].frame, rows.v[i].size,
			rows.v[i].capture_ns, rows.v[i].recv_ns);
	if (fclose(out))
		die("write %s: %s", o->out, strerror(errno));

	fprintf(stderr, "kquic: received %zu frames, %" PRIu64 " bytes", rows.len, bytes);
	if (last > first)
		fprintf(stderr, ", %.3f Gbit/s", (double)bytes * 8 / (double)(last - first));
	fprintf(stderr, "\n");
	return 0;
}

/* Client: captures frames on a schedule and writes them, one writer, in order. */

struct frame {
	struct frame *next;
	uint64_t group, index;
	uint32_t size;
	bool last; // last frame of its group: carries FIN
	uint8_t *data;
};

enum group_state {
	GROUP_OPEN,     // still being written or in flight
	GROUP_DONE,     // the peer acknowledged every byte
	GROUP_RESET,    // the sender reset it
};

struct group {
	uint64_t first_capture;
	enum group_state state;
};

struct client {
	const struct options *o;
	int fd;

	pthread_mutex_t lock;
	pthread_cond_t cond;
	struct frame *head, *tail; // captured, not yet written
	struct group *groups;
	uint64_t ngroups;
	uint64_t open;   // groups neither done nor reset
	bool captured;   // the capture schedule finished
	bool stop;       // drain deadline passed: writer and reader exit
	uint64_t written_bytes;

	struct row *captures;
	size_t ncaptures, capcap;
};

static int64_t group_sid(uint64_t group)
{
	return (int64_t)(group << 2) | QUIC_STREAM_TYPE_UNI_MASK;
}

// Called with the lock held.
static void group_finish(struct client *c, uint64_t group, enum group_state state)
{
	struct group *g = &c->groups[group];

	if (g->state != GROUP_OPEN)
		return;
	g->state = state;
	c->open--;
	pthread_cond_broadcast(&c->cond);
}

// Writes all of a frame, waking every POLL_MS to honor stop. Returns false if it stopped
// or the group was reset underneath it.
static bool write_frame(struct client *c, struct frame *f)
{
	uint32_t off = 0;
	uint32_t flags = f->index == 0 ? MSG_QUIC_STREAM_NEW | MSG_QUIC_STREAM_UNI : 0;

	if (f->last)
		flags |= MSG_QUIC_STREAM_FIN;
	while (off < f->size) {
		ssize_t n = quic_sendmsg(c->fd, f->data + off, f->size - off, group_sid(f->group), flags);
		bool give_up;

		if (n >= 0) {
			off += (uint32_t)n;
			flags &= ~(uint32_t)MSG_QUIC_STREAM_NEW;
			pthread_mutex_lock(&c->lock);
			c->written_bytes += (uint64_t)n;
			pthread_mutex_unlock(&c->lock);
			continue;
		}
		pthread_mutex_lock(&c->lock);
		give_up = c->stop || c->groups[f->group].state == GROUP_RESET;
		pthread_mutex_unlock(&c->lock);
		if (give_up)
			return false;
		// ENOSPC is EAGAIN while blocked on flow control rather than the send buffer.
		if (errno != EAGAIN && errno != ENOSPC)
			die("sendmsg group %" PRIu64 ": %s", f->group, strerror(errno));
	}
	return true;
}

static void *writer(void *arg)
{
	struct client *c = arg;

	for (;;) {
		struct frame *f;
		bool skip;

		pthread_mutex_lock(&c->lock);
		while (!c->head && !c->stop && !c->captured)
			pthread_cond_wait(&c->cond, &c->lock);
		if (c->stop || !c->head) {
			pthread_mutex_unlock(&c->lock);
			return NULL;
		}
		f = c->head;
		c->head = f->next;
		if (!c->head)
			c->tail = NULL;
		skip = c->groups[f->group].state == GROUP_RESET;
		pthread_mutex_unlock(&c->lock);

		if (!skip)
			write_frame(c, f);
		free(f->data);
		free(f);
	}
}

// Reads stream-update events: a stream whose last byte or reset was acknowledged is done.
static void *reader(void *arg)
{
	struct client *c = arg;
	uint8_t buf[256];

	for (;;) {
		uint32_t flags = 0;
		int64_t sid = 0;
		ssize_t n = quic_recvmsg(c->fd, buf, sizeof(buf), &sid, &flags);
		struct quic_stream_update u;
		uint64_t group;

		if (n < 0) {
			bool stop;

			pthread_mutex_lock(&c->lock);
			stop = c->stop;
			pthread_mutex_unlock(&c->lock);
			if (stop)
				return NULL;
			if (errno == EAGAIN)
				continue;
			die("recvmsg: %s", strerror(errno));
		}
		if (!(flags & MSG_QUIC_NOTIFICATION))
			die("unexpected data from the server");
		if (buf[0] != QUIC_EVENT_STREAM_UPDATE)
			continue;
		if ((size_t)n < 1 + sizeof(u))
			die("short stream update event");
		memcpy(&u, buf + 1, sizeof(u));
		group = (uint64_t)u.id >> 2;

		pthread_mutex_lock(&c->lock);
		if (group >= c->ngroups)
			die("event for unknown stream %" PRId64, u.id);
		if (u.state == QUIC_STREAM_SEND_STATE_RECVD)
			group_finish(c, group, GROUP_DONE);
		else if (u.state == QUIC_STREAM_SEND_STATE_RESET_RECVD)
			group_finish(c, group, GROUP_RESET);
		pthread_mutex_unlock(&c->lock);
	}
}

static void capture(struct client *c, uint64_t group, uint64_t index, uint32_t size, bool last,
		    uint64_t ts)
{
	struct frame *f = malloc(sizeof(*f));

	if (!f)
		die("out of memory");
	*f = (struct frame){ .group = group, .index = index, .size = size, .last = last };
	f->data = calloc(1, size);
	if (!f->data)
		die("out of memory");
	put_u32(f->data, size);
	put_u64(f->data + 8, group);
	put_u64(f->data + 16, index);
	put_u64(f->data + 24, ts);

	if (c->ncaptures == c->capcap) {
		c->capcap = c->capcap ? c->capcap * 2 : 4096;
		c->captures = realloc(c->captures, c->capcap * sizeof(*c->captures));
		if (!c->captures)
			die("out of memory");
	}
	c->captures[c->ncaptures++] = (struct row){
		.group = group, .frame = index, .size = size, .capture_ns = ts,
	};

	pthread_mutex_lock(&c->lock);
	if (c->tail)
		c->tail->next = f;
	else
		c->head = f;
	c->tail = f;
	pthread_cond_broadcast(&c->cond);
	pthread_mutex_unlock(&c->lock);
}

// Resets every unfinished group whose first frame is older than --reset-after.
static void reset_stale(struct client *c, uint64_t now)
{
	for (uint64_t g = 0; g + 1 < c->ngroups; g++) {
		struct quic_errinfo info = { .stream_id = group_sid(g) };
		bool stale;

		pthread_mutex_lock(&c->lock);
		stale = c->groups[g].state == GROUP_OPEN &&
			now - c->groups[g].first_capture > c->o->reset_after_ns;
		if (stale)
			group_finish(c, g, GROUP_RESET);
		pthread_mutex_unlock(&c->lock);
		if (!stale)
			continue;
		// EINVAL: the peer acknowledged the whole stream since we last heard.
		if (setsockopt(c->fd, SOL_QUIC, QUIC_SOCKOPT_STREAM_RESET, &info, sizeof(info)) &&
		    errno != EINVAL)
			die("reset group %" PRIu64 ": %s", g, strerror(errno));
	}
}

static void new_group(struct client *c, uint64_t ts)
{
	pthread_mutex_lock(&c->lock);
	if (c->ngroups == MAX_STREAMS)
		die("more than %d groups", MAX_STREAMS);
	c->groups[c->ngroups++] = (struct group){ .first_capture = ts };
	c->open++;
	pthread_mutex_unlock(&c->lock);
}

static void capture_media(struct client *c)
{
	const struct options *o = c->o;
	uint64_t period = 1000000000ull / o->fps;
	uint64_t frames = (uint64_t)(o->duration * o->fps);
	// Each group carries its share of the bitrate: one keyframe worth R deltas, then gop-1 deltas.
	uint64_t group_bytes = o->bitrate / 8 * o->gop / o->fps;
	uint64_t delta = group_bytes / (o->keyframe_ratio + o->gop - 1);
	uint64_t start = now_ns();

	if (delta < HEADER || delta * o->keyframe_ratio > MAX_FRAME)
		die("frame sizes out of range: delta %" PRIu64 " bytes", delta);

	for (uint64_t i = 0; i < frames; i++) {
		uint64_t ts = start + i * period;
		uint64_t group = i / o->gop, index = i % o->gop;
		uint32_t size = (uint32_t)(index ? delta : delta * o->keyframe_ratio);

		sleep_until(ts);
		if (!index) {
			new_group(c, ts);
			if (o->reset_after_ns)
				reset_stale(c, ts);
		}
		capture(c, group, index, size, index + 1 == o->gop || i + 1 == frames, ts);
	}
}

// One stream, frames written back to back; each is captured the moment the writer can take it.
static void capture_bulk(struct client *c)
{
	const struct options *o = c->o;
	uint64_t end = now_ns() + (uint64_t)(o->duration * 1e9);
	struct frame f = { .size = o->frame_size };

	f.data = calloc(1, o->frame_size);
	if (!f.data)
		die("out of memory");
	new_group(c, now_ns());
	for (;;) {
		uint64_t ts = now_ns();

		f.last = ts >= end;
		if (f.last)
			break;
		put_u32(f.data, f.size);
		put_u64(f.data + 16, f.index);
		put_u64(f.data + 24, ts);
		if (c->ncaptures == c->capcap) {
			c->capcap = c->capcap ? c->capcap * 2 : 4096;
			c->captures = realloc(c->captures, c->capcap * sizeof(*c->captures));
			if (!c->captures)
				die("out of memory");
		}
		c->captures[c->ncaptures++] = (struct row){
			.frame = f.index, .size = f.size, .capture_ns = ts,
		};
		write_frame(c, &f);
		f.index++;
	}
	// An empty write carries the FIN.
	while (quic_sendmsg(c->fd, NULL, 0, group_sid(0), MSG_QUIC_STREAM_FIN) < 0)
		if (errno != EAGAIN && errno != ENOSPC)
			die("sendmsg FIN: %s", strerror(errno));
	free(f.data);
}

static int run_client(const struct options *o)
{
	struct quic_event_option ev = { .type = QUIC_EVENT_STREAM_UPDATE, .on = 1 };
	struct client c = { .o = o };
	struct sockaddr_storage ra;
	pthread_t wt = 0, rt;
	uint64_t start, deadline;
	socklen_t len;
	FILE *out;

	pthread_condattr_t attr;

	pthread_mutex_init(&c.lock, NULL);
	pthread_condattr_init(&attr);
	pthread_condattr_setclock(&attr, CLOCK_MONOTONIC);
	pthread_cond_init(&c.cond, &attr);
	c.groups = calloc(MAX_STREAMS, sizeof(*c.groups));
	if (!c.groups)
		die("out of memory");

	parse_addr(o->addr, &ra, &len);
	c.fd = quic_socket(o, ra.ss_family);
	if (connect(c.fd, (struct sockaddr *)&ra, len))
		die("connect %s: %s", o->addr, strerror(errno));
	client_handshake(c.fd, o->ca);
	check_cc(c.fd, o->cc);
	if (setsockopt(c.fd, SOL_QUIC, QUIC_SOCKOPT_EVENT, &ev, sizeof(ev)))
		die("setsockopt event: %s", strerror(errno));
	set_timeouts(c.fd);

	if (pthread_create(&rt, NULL, reader, &c))
		die("pthread_create");
	start = now_ns();
	if (o->bulk) {
		capture_bulk(&c);
	} else {
		if (pthread_create(&wt, NULL, writer, &c))
			die("pthread_create");
		capture_media(&c);
	}

	// Drain: wait for every group to be acknowledged or reset, for at most DRAIN_NS.
	deadline = now_ns() + DRAIN_NS;
	pthread_mutex_lock(&c.lock);
	c.captured = true;
	pthread_cond_broadcast(&c.cond);
	while (c.open && now_ns() < deadline) {
		struct timespec t = {
			.tv_sec = (time_t)(deadline / 1000000000ull),
			.tv_nsec = (long)(deadline % 1000000000ull),
		};

		pthread_cond_timedwait(&c.cond, &c.lock, &t);
	}
	c.stop = true;
	pthread_cond_broadcast(&c.cond);
	pthread_mutex_unlock(&c.lock);
	if (wt)
		pthread_join(wt, NULL);
	pthread_join(rt, NULL);
	close(c.fd);

	out = fopen(o->out, "w");
	if (!out)
		die("open %s: %s", o->out, strerror(errno));
	fprintf(out, "group,frame,size,capture_ns\n");
	for (size_t i = 0; i < c.ncaptures; i++)
		fprintf(out, "%" PRIu64 ",%" PRIu64 ",%u,%" PRIu64 "\n", c.captures[i].group,
			c.captures[i].frame, c.captures[i].size, c.captures[i].capture_ns);
	if (fclose(out))
		die("write %s: %s", o->out, strerror(errno));

	fprintf(stderr, "kquic: captured %zu frames, wrote %" PRIu64 " bytes in %.2fs, %" PRIu64
		" of %" PRIu64 " groups unfinished at close\n",
		c.ncaptures, c.written_bytes, (double)(now_ns() - start) / 1e9, c.open, c.ngroups);
	return 0;
}

int main(int argc, char *argv[])
{
	struct options o = {};

	parse_options(argc, argv, &o);
	return o.server ? run_server(&o) : run_client(&o);
}
