{ pkgs, moq }:

let
  inherit (pkgs) lib;

  has = value: text: lib.hasInfix value text;
  assertThat = condition: message: if condition then true else throw message;

  stock = moq;
  enabled = moq.override {
    features = [
      "jemalloc"
      "kodecs-h264-encode"
    ];
  };
  duplicate = moq.override {
    features = [
      "jemalloc"
      "jemalloc"
      "kodecs-h264-encode"
      "kodecs-h264-encode"
    ];
  };
  attrsEnabled = moq.overrideAttrs (old: {
    buildFeatures = old.buildFeatures ++ [ "kodecs-h264-encode" ];
  });
  empty = moq.override { features = [ ]; };
  openh264 = moq.override {
    features = [
      "jemalloc"
      "openh264"
    ];
  };

  checks = [
    (assertThat (stock.buildFeatures == [ "jemalloc" ]) "stock features changed")
    (assertThat (stock.hardeningDisable == [ "fortify" ]) "stock jemalloc hardening changed")
    (assertThat (has "--features jemalloc" stock.buildPhase) "stock feature flag missing")
    (assertThat (has "LICENSE-OPUS" stock.postInstall) "stock Opus license missing")
    (assertThat (has "LICENSE-IJG" stock.postInstall) "stock IJG license missing")
    (assertThat (!has "LICENSE-OPENH264" stock.postInstall) "stock OpenH264 license leaked")

    (assertThat (
      enabled.buildFeatures == [
        "jemalloc"
        "kodecs-h264-encode"
      ]
    ) "override features missing")
    (assertThat (has "--features jemalloc,kodecs-h264-encode" enabled.buildPhase) "override feature flag missing")
    (assertThat (enabled.hardeningDisable == [ "fortify" ]) "override jemalloc hardening changed")
    (assertThat (!has "LICENSE-OPENH264" enabled.postInstall) "unexpected OpenH264 license")

    (assertThat (duplicate.buildPhase == enabled.buildPhase) "duplicate features changed build phase")
    (assertThat (
      duplicate.hardeningDisable == enabled.hardeningDisable
    ) "duplicate features changed hardening")

    (assertThat (
      attrsEnabled.buildFeatures == [
        "jemalloc"
        "kodecs-h264-encode"
      ]
    ) "overrideAttrs features missing")
    (assertThat (has "--features jemalloc,kodecs-h264-encode" attrsEnabled.buildPhase) "overrideAttrs feature flag missing")
    (assertThat (
      attrsEnabled.hardeningDisable == [ "fortify" ]
    ) "overrideAttrs jemalloc hardening changed")

    (assertThat (empty.buildFeatures == [ ]) "empty features were not applied")
    (assertThat (!has "--features" empty.buildPhase) "empty features emitted a feature flag")
    (assertThat (empty.hardeningDisable == [ ]) "empty features kept fortify disabled")

    (
      let
        attrsEmpty = moq.overrideAttrs (_: {
          buildFeatures = [ ];
        });
      in
      assertThat (!has "--features" attrsEmpty.buildPhase) "empty overrideAttrs emitted a feature flag"
    )

    (assertThat (has "LICENSE-OPENH264" openh264.postInstall) "OpenH264 license missing")
    (
      let
        attrsOpenH264 = moq.overrideAttrs (_: {
          buildFeatures = [
            "jemalloc"
            "openh264"
          ];
        });
      in
      assertThat (has "LICENSE-OPENH264" attrsOpenH264.postInstall) "overrideAttrs OpenH264 license missing"
    )
  ];
in
assert builtins.all (value: value) checks;
pkgs.runCommand "moq-feature-overrides" { } "touch $out"
