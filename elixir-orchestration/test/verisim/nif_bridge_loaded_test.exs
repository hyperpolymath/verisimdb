# SPDX-License-Identifier: MPL-2.0

defmodule VeriSim.NifBridgeLoadedTest do
  @moduledoc """
  Exercises the compiled Rust NIF (`rust-core/verisim-nif`), not the
  pure-Elixir fallback.

  Every operation is still a scaffold, and the property that matters is that
  each one fails loudly. An earlier NIF returned canned success (`delete_octad`
  replied "deleted" having deleted nothing), which was silent data loss.

  The fallback stubs answer `{:error, :nif_not_loaded}`; the real library
  answers `{:error, :not_implemented}`. Asserting the exact atom therefore
  proves the compiled NIF was loaded and answered.

  Tagged `:nif`: runs only when the library is in `priv/native/`
  (see `test_helper.exs`).
  """
  use ExUnit.Case, async: true

  alias VeriSim.{NifBridge, Transport}

  @moduletag :nif

  @operations [
    create_octad: [~s({"document":{"title":"t","body":"b"}})],
    get_octad: ["e-1"],
    delete_octad: ["e-1"],
    search_text: ["q", 10],
    search_vector: ["[0.1,0.2,0.3]", 5],
    list_octads: [10, 0],
    get_drift_score: ["e-1"],
    trigger_normalise: ["e-1"]
  ]

  setup_all do
    nif_path = Path.join(:code.priv_dir(:verisim), "native/libverisim_nif.so")
    assert File.exists?(nif_path), "built NIF missing at #{nif_path}"
    :ok
  end

  for {fun, args} <- @operations do
    test "#{fun} is answered by the compiled NIF and fails loudly" do
      assert {:error, :not_implemented} =
               apply(NifBridge, unquote(fun), unquote(Macro.escape(args)))
    end
  end

  test "the loaded NIF is not reported as operational" do
    # loaded? is true only for a success result, which no operation returns.
    refute NifBridge.loaded?()
  end

  test "auto transport keeps using HTTP while the NIF is non-operational" do
    previous = System.get_env("VERISIM_TRANSPORT")
    System.put_env("VERISIM_TRANSPORT", "auto")
    on_exit(fn -> restore_env("VERISIM_TRANSPORT", previous) end)
    refute Transport.use_nif?()
  end

  defp restore_env(key, nil), do: System.delete_env(key)
  defp restore_env(key, value), do: System.put_env(key, value)
end
