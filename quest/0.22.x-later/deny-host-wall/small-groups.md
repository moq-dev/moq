# [S] Fix the smaller host wall groups in tests

## Goal

None of these reach the host wall in tests under `KIO_DENY_HOST_WALL=1`: `moq_bench::stats::Latency::snapshot` (9), `moq_net::stats::Scope::announce` (6), `moq_relay::session::Registry::register` (4), `moq_audio::decode::Consumer::next` (4), `moq_hls::export` (4), `moq_net::lite::publisher::AuthServe::write` (2).
