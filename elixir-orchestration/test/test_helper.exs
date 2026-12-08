# SPDX-License-Identifier: MPL-2.0

# Integration tests (federation adapters and anything else needing live
# external services) are excluded by default so plain \`mix test\` is
# self-contained. Run them with: mix test --include integration
#
# Tests tagged :nif exercise the compiled Rust NIF itself
# (rust-core/verisim-nif) and run only when it has been built into
# priv/native/. CI sets VERISIM_REQUIRE_NIF=1 so a missing library fails the
# run instead of silently skipping it.
nif_path = Path.join(:code.priv_dir(:verisim), "native/libverisim_nif.so")
nif_required? = System.get_env("VERISIM_REQUIRE_NIF") == "1"

if nif_required? and not File.exists?(nif_path) do
  raise "VERISIM_REQUIRE_NIF=1 but #{nif_path} does not exist; " <>
          "build it with `cargo build -p verisim-nif` and copy " <>
          "target/debug/libverisim_nif.so into elixir-orchestration/priv/native/"
end

exclude = if File.exists?(nif_path), do: [:integration], else: [:integration, :nif]

# Tests tagged :real_vclt_gate drive the real `vclt-gate` binary from vcl-ut.
# They run only when VERISIM_TEST_REAL_VCLT_GATE names that binary; a path
# that does not exist fails the run instead of silently skipping it.
real_gate = System.get_env("VERISIM_TEST_REAL_VCLT_GATE")

if real_gate not in [nil, ""] and not File.exists?(real_gate) do
  raise "VERISIM_TEST_REAL_VCLT_GATE=#{real_gate} does not exist"
end

exclude = if real_gate in [nil, ""], do: [:real_vclt_gate | exclude], else: exclude
ExUnit.start(exclude: exclude)
