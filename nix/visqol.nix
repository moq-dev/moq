{
  stdenv,
  fetchFromGitHub,
  pkg-config,
  protobuf,
  abseil-cpp,
  armadillo,
  libsvm,
  pffft,
  gtest,
}:
# Use the reference CLI and its 12 full-band conformance cases. Contrabassoon
# scores 2.34687 upstream, 4.09317 with visqol-rs 0.4.1 and 2.3467514 with
# visqol-python 3.8.0, both outside Google's 0.0001 tolerance.
stdenv.mkDerivation {
  pname = "visqol";
  version = "3.33";
  src = fetchFromGitHub {
    owner = "google";
    repo = "visqol";
    rev = "a1598b143e73441b19d7ca054f55cd8f920565bf";
    hash = "sha256-jVouVo6/VXk17x9Y/0NQPkPLmdHdJcYl626ViRh5W24=";
  };
  nativeBuildInputs = [
    pkg-config
    protobuf
  ];
  nativeCheckInputs = [ gtest ];
  buildInputs = [
    protobuf
    abseil-cpp
    armadillo
    libsvm
    pffft
  ];

  # The full-band SVR model needs neither TensorFlow Lite nor the speech lattice.
  postPatch = ''
    rm src/tflite_quality_mapper.cc src/visqol_api.cc
    sed -i '/#include "tflite_quality_mapper.h"/d
      /\/\/ Speech mode is always/,/Path(), 21);/c\      return absl::UnimplementedError("Speech lattice unavailable");
    ' src/visqol_manager.cc
  '';

  buildPhase = ''
    # Only the full-band cases use the model packaged here.
    sed -i '/^TEST_P(/a\  if (GetParam().test_inputs.use_speech_mode) GTEST_SKIP();' tests/conformance_test.cc
    protoc --cpp_out=. src/proto/*.proto
    make -j"$NIX_BUILD_CORES" -f - <<'MAKE'
    .RECIPEPREFIX := >
    sources := $(wildcard src/*.cc src/proto/*.cc)
    CXXFLAGS := -std=c++20 -O2 -I. -Isrc/include -I${pffft}/include/pffft -I${libsvm}/include/libsvm
    all: visqol conformance
    objects := $(filter-out src/main.o,$(sources:.cc=.o))
    conformance: tests/conformance_test.o $(objects)
    >$(CXX) -o $@ $^ $(shell pkg-config --libs protobuf absl_flags_parse absl_flags_usage gtest_main) -larmadillo -lsvm -lpffft
    visqol: src/main.o $(objects)
    >$(CXX) -o $@ $^ $(shell pkg-config --libs protobuf absl_flags_parse absl_flags_usage) -larmadillo -lsvm -lpffft
    MAKE
  '';

  doCheck = true;
  checkPhase = "OPENBLAS_NUM_THREADS=1 ./conformance";

  installPhase = ''
    install -Dm755 visqol "$out/bin/visqol"
    install -Dm644 model/libsvm_nu_svr_model.txt "$out/share/visqol/libsvm_nu_svr_model.txt"
  '';
}
