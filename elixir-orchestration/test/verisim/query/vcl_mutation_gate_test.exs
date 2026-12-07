# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Query.VCLMutationGateTest do
  @moduledoc """
  Mutations must pass the VCL-total gate before they write.

  The gate contract (vcl-ut `docs/vclt-gate-contract.adoc` §"Invocation
  point") places the gate ahead of any statement that mutates live state.
  These tests configure a gate that rejects, submit INSERT / UPDATE / DELETE
  through every entry point, and observe two things directly: whether the
  gate was asked, and whether a write reached the backend.

  The backend is `VeriSim.Test.RecordingBackend`, so "no write happened" is
  an observation of the wire, not an inference from the return value.
  """

  # Mutates the process-global environment and application config.
  use ExUnit.Case, async: false

  alias VeriSim.Query.{VCLBridge, VCLExecutor}
  alias VeriSim.Test.RecordingBackend

  @delete "DELETE HEXAD victim-1"
  @update "UPDATE HEXAD victim-1 SET title = 'owned'"
  @insert "INSERT HEXAD WITH DOCUMENT(title = 'owned')"

  setup do
    # The bridge is not in the application supervision tree; without the
    # external parser it falls back to the built-in one.
    case VCLBridge.start_link([]) do
      {:ok, _pid} -> :ok
      {:error, {:already_started, _pid}} -> :ok
    end

    server = start_supervised!({Bandit, RecordingBackend.bandit_options(self())})
    url = RecordingBackend.base_url(server)
    previous_url = Application.get_env(:verisim, :rust_core_url)
    Application.put_env(:verisim, :rust_core_url, url)

    on_exit(fn ->
      System.delete_env("VERISIM_VCLT_GATE")
      Application.put_env(:verisim, :rust_core_url, previous_url)
    end)

    :ok
  end

  # A gate that records the statement it was asked about and then exits with
  # `exit_code`. Exit 1 is a rendered rejection, exit 2 a gate fault.
  defp install_gate(tmp, exit_code) do
    stub = Path.join(tmp, "gate-exit-#{exit_code}")
    seen = Path.join(tmp, "gate-saw")

    File.write!(stub, """
    #!/bin/sh
    cat "$2" >> #{shell_quote(seen)}
    echo >> #{shell_quote(seen)}
    echo '{"certified_level":-1,"levels":[{"level":4,"name":"InjectionProof","status":"fail","reason":"WHERE clause contains a raw string literal"}]}'
    exit #{exit_code}
    """)

    File.chmod!(stub, 0o755)
    System.put_env("VERISIM_VCLT_GATE", stub)
    seen
  end

  defp statements_seen(seen) do
    case File.read(seen) do
      {:ok, body} ->
        body
        |> String.split("\n", trim: true)
        |> Enum.map(&Jason.decode!/1)
        |> Enum.map(& &1["statement"])

      {:error, :enoent} ->
        []
    end
  end

  defp shell_quote(str), do: "'" <> String.replace(str, "'", "'\\''") <> "'"

  describe "a rejecting gate, statement entry point" do
    for {verb, statement} <- [{"DELETE", @delete}, {"UPDATE", @update}, {"INSERT", @insert}] do
      @tag :tmp_dir
      test "#{verb} is rejected and never reaches the backend", %{tmp_dir: tmp} do
        seen = install_gate(tmp, 1)
        statement = unquote(statement)

        result = VCLBridge.parse_and_execute_statement(statement)

        assert statements_seen(seen) == [statement],
               "the gate was not asked about the mutation"

        assert {:error, {:vclt_gate_rejected, reasons}} = result
        assert Enum.any?(reasons, &String.contains?(&1, "InjectionProof"))
        refute_received {:backend_request, _method, _path}
      end
    end
  end

  describe "a rejecting gate, string entry point" do
    @tag :tmp_dir
    test "execute_string/2 asks the gate about a mutation", %{tmp_dir: tmp} do
      seen = install_gate(tmp, 1)

      assert {:error, {:vclt_gate_rejected, _reasons}} = VCLExecutor.execute_string(@delete)
      assert statements_seen(seen) == [@delete]
      refute_received {:backend_request, _method, _path}
    end
  end

  describe "a configured gate, AST entry points" do
    @tag :tmp_dir
    test "execute_mutation/2 with the statement text is gated", %{tmp_dir: tmp} do
      seen = install_gate(tmp, 1)
      mutation = %{TAG: "Delete", octadId: "victim-1", proof: nil}

      assert {:error, {:vclt_gate_rejected, _reasons}} =
               VCLExecutor.execute_mutation(mutation, statement: @delete)

      assert statements_seen(seen) == [@delete]
      refute_received {:backend_request, _method, _path}
    end

    @tag :tmp_dir
    test "execute_mutation/2 without the statement text fails closed", %{tmp_dir: tmp} do
      # The gate decides on source text. An AST with no text cannot be put to
      # it, so with a gate configured there is no verdict and no write.
      install_gate(tmp, 0)

      for mutation <- [
            %{TAG: "Delete", octadId: "victim-1", proof: nil},
            %{TAG: "Update", octadId: "victim-1", sets: [{"title", "owned"}], proof: nil},
            %{TAG: "Insert", modalities: %{document: %{title: "owned"}}, proof: nil}
          ] do
        assert {:error, :vclt_gate_statement_missing} = VCLExecutor.execute_mutation(mutation)
      end

      refute_received {:backend_request, _method, _path}
    end

    @tag :tmp_dir
    test "execute_statement/2 without the statement text fails closed", %{tmp_dir: tmp} do
      install_gate(tmp, 0)
      mutation = %{TAG: "Delete", octadId: "victim-1", proof: nil}

      assert {:error, :vclt_gate_statement_missing} =
               VCLExecutor.execute_statement(%{TAG: "Mutation", _0: mutation})

      assert {:error, :vclt_gate_statement_missing} =
               VCLExecutor.execute_statement(%{type: :mutation, mutation: mutation})

      refute_received {:backend_request, _method, _path}
    end
  end

  describe "a gate that cannot render a verdict" do
    @tag :tmp_dir
    test "a gate fault blocks the mutation", %{tmp_dir: tmp} do
      install_gate(tmp, 2)

      assert {:error, :vclt_gate_unavailable} = VCLBridge.parse_and_execute_statement(@delete)
      refute_received {:backend_request, _method, _path}
    end

    test "a missing gate binary blocks the mutation" do
      System.put_env("VERISIM_VCLT_GATE", "/nonexistent/vclt-gate")

      assert {:error, :vclt_gate_unavailable} = VCLBridge.parse_and_execute_statement(@delete)
      refute_received {:backend_request, _method, _path}
    end
  end

  describe "an admitting gate" do
    @tag :tmp_dir
    test "the mutation is asked about once and then written", %{tmp_dir: tmp} do
      seen = install_gate(tmp, 0)

      assert {:ok, %{operation: :delete}} = VCLBridge.parse_and_execute_statement(@delete)
      assert statements_seen(seen) == [@delete]
      assert_received {:backend_request, "DELETE", "/api/v1/octads/victim-1"}
    end
  end

  describe "no gate configured" do
    test "mutations run as before (the gate is opt-in)" do
      System.delete_env("VERISIM_VCLT_GATE")

      assert {:ok, %{operation: :delete}} = VCLBridge.parse_and_execute_statement(@delete)
      assert_received {:backend_request, "DELETE", "/api/v1/octads/victim-1"}

      assert {:ok, %{operation: :delete}} =
               VCLExecutor.execute_mutation(%{TAG: "Delete", octadId: "victim-1", proof: nil})

      assert_received {:backend_request, "DELETE", "/api/v1/octads/victim-1"}
    end
  end

  describe "the real vclt-gate binary" do
    # Runs only when VERISIM_TEST_REAL_VCLT_GATE names a built `vclt-gate`
    # (vcl-ut `src/interface/parse`); see test_helper.exs.
    @describetag :real_vclt_gate

    test "legacy INSERT / UPDATE / DELETE are inadmissible and do not write" do
      System.put_env("VERISIM_VCLT_GATE", System.fetch_env!("VERISIM_TEST_REAL_VCLT_GATE"))

      for statement <- [@delete, @update, @insert] do
        assert {:error, {:vclt_gate_rejected, reasons}} =
                 VCLBridge.parse_and_execute_statement(statement)

        assert Enum.any?(reasons, &String.contains?(&1, "ParseSafe"))
      end

      refute_received {:backend_request, _method, _path}
    end
  end
end
