// SPDX-License-Identifier: GPL-2.0-or-later
#pragma once
#include <obs-module.h>

#include <moq/moq.hpp>

#include <string>
#include <vector>

// Advanced MoQ connection settings.
//
// One set of keys on an obs_data_t backs every surface that edits them: the service
// properties page, the dock's advanced dialog, and the output that reads them at connect
// time. The fields are described once in Fields() so both UIs are generated from the
// same list; adding a knob means adding a Field entry and one config field in Configure.
namespace MoQSettings {

// Whether any of this applies. With it off the output dials with the library defaults and
// ignores every other key.
inline constexpr const char *ENABLED = "advanced";

// The value a Choice field carries when the user hasn't picked: leave the knob wherever
// the library puts it. An empty string, so it round-trips through obs_data as "no
// choice" without a separate flag.
inline constexpr const char *AUTO = "";

// What kind of widget a field needs.
enum class Kind {
	Bool,
	Int,
	Text,
	// A file path; Filter names what to accept.
	File,
	Directory,
	// A fixed set of values, or a suggested set when Editable is set.
	Choice,
};

// One entry in a Choice field's menu.
struct Option {
	const char *label;
	const char *value;
};

// A single advanced setting, rendered by both UIs and read by BuildConfig.
struct Field {
	const char *key;
	const char *label;
	// Longer explanation, shown as a tooltip. May be null.
	const char *tooltip;
	Kind kind;

	// Int only.
	long long min;
	long long max;
	long long step;

	// Defaults. Only the one matching kind is meaningful.
	bool bool_default;
	long long int_default;
	const char *text_default;

	// Choice only. Editable lets the user type a value that isn't listed.
	std::vector<Option> options;
	bool editable;

	// File only: an OBS path filter, e.g. "PEM (*.pem);;All (*)".
	const char *filter;
};

// Every advanced setting, in display order.
const std::vector<Field> &Fields();

// Register the defaults from Fields(). Call from the service's get_defaults.
void Defaults(obs_data_t *settings);

// Store an Int field's value from a UI. A value equal to the field's default clears the user
// value instead of storing it, so saving an untouched field keeps it a default.
void SetInt(obs_data_t *settings, const Field &field, long long value);

// Add the checkable "Advanced" group to a properties list.
void AddProperties(obs_properties_t *props);

// Fill a client's config from these settings before the client is built.
//
// Returns why a stored setting can't be expressed in the config, such as an unknown choice
// or an integer outside its field's range, or an empty string. Everything
// else is validated by moq-ffi when it builds the client: a value it rejects, such as a
// bind address that doesn't parse, fails `moq::Client::init` with a `Config` error naming
// it. Either way the caller should refuse to start rather than dial with a setting the
// user asked for silently dropped.
std::string Configure(obs_data_t *settings, moq::ClientConfig &config);

} // namespace MoQSettings
