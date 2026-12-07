# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Query.VCLTGate do
  @moduledoc """
  VCL-total gate integration (consumer half).

  When the `VERISIM_VCLT_GATE` environment variable is set to the path of
  the `vclt-gate` binary (from the vcl-ut repo), every VCL statement that
  reaches `VCLExecutor` as source text, read or write, is checked for
  VCL-total admissibility **before** execution.  Inadmissible statements
  are rejected with reasons; gate errors fail closed.

  ## Fail-closed policy

  | Gate result   | Action                                   |
  |---------------|------------------------------------------|
  | :skip         | Gate not configured — proceed normally   |
  | :admit        | Gate exit 0 — proceed                    |
  | {:reject, rs} | Gate exit 1 — caller should return 422   |
  | {:error, ...} | Gate exit 2 / missing / timeout — block  |

  ## Mutations are gated

  INSERT / UPDATE / DELETE pass through this gate before they write, as the
  contract requires (§"Invocation point": ahead of any statement that mutates
  live state).  Proof verification (`verify_multi_proof`) is a separate,
  later check and does not replace the gate.  The gate decides on source
  text, so `VCLExecutor.execute_mutation/2` refuses a mutation AST that
  arrives without its statement while a gate is configured.

  The gate's current grammar does not include the legacy INSERT / UPDATE /
  DELETE verbs, so with a real `vclt-gate` configured those statements are
  inadmissible (L0 ParseSafe) and do not write.

  ## Binary protocol

  Invocation: `vclt-gate --input <path>`, where the file holds one JSON
  object, UTF-8, no length prefix. The file lives in a private 0o700
  directory created for the call and removed afterwards.
  Exit 0: admitted — JSON `{"certified_level": N, "levels": [...]}`
  Exit 1: rejected — JSON `{"certified_level": -1, "levels": [...]}`
  Exit 2: internal gate error (treat as gate failure).

  See `vcl-ut/docs/vclt-gate-contract.adoc` for the full spec.
  """

  require Logger

  @gate_timeout_ms 5_000

  @doc """
  Check a VCL statement against the vclt-gate binary.

  `schema` is an optional map following the OctadSchema JSON encoding
  defined in `vclt-gate-contract.adoc`.  Pass `%{}` if no schema is
  known; the gate will operate in schema-free mode (L0–L4 only).

  Returns:
  - `:skip` — `VERISIM_VCLT_GATE` not set; caller must proceed normally
  - `:admit` — gate admitted the statement (exit 0)
  - `{:reject, reasons}` — gate rejected the statement (exit 1); `reasons`
    is a non-empty list of human-readable strings
  - `{:error, :gate_failed}` — gate unavailable or timed out; fail closed
  """
  @spec check(String.t(), map()) ::
          :skip | :admit | {:reject, [String.t()]} | {:error, :gate_failed}
  def check(statement, schema \\ %{}) do
    case certify(statement, schema) do
      {:admit, _level} -> :admit
      other -> other
    end
  end

  @doc """
  Like `check/2`, but an admission carries the level the gate certified.

  Returns `{:admit, level}` where `level` is the gate's `certified_level`
  (an integer `0..10`), or `{:admit, nil}` when the gate exited 0 without
  reporting one. A `nil` level is an admission with no established level:
  callers that bind a level into a certificate must treat it as absent.
  """
  @spec certify(String.t(), map()) ::
          :skip
          | {:admit, 0..10 | nil}
          | {:reject, [String.t()]}
          | {:error, :gate_failed}
  def certify(statement, schema \\ %{}) do
    case gate_path() do
      nil -> :skip
      path -> run_gate(path, statement, schema)
    end
  end

  @doc """
  Whether a gate is configured (`VERISIM_VCLT_GATE` set and non-empty).
  """
  @spec configured?() :: boolean()
  def configured?, do: gate_path() != nil

  # ---------------------------------------------------------------------------
  # Private
  # ---------------------------------------------------------------------------

  defp gate_path do
    case System.get_env("VERISIM_VCLT_GATE") do
      nil -> nil
      "" -> nil
      path -> path
    end
  end

  defp run_gate(path, statement, schema) do
    payload =
      Jason.encode!(%{
        "schema_version" => 1,
        "statement" => statement,
        "schema" => schema
      })

    case VeriSim.PrivateTempFile.with_file("vclt-gate-", "request.json", payload, fn request ->
           await_gate(path, request)
         end) do
      {:ok, verdict} ->
        verdict

      {:error, reason} ->
        Logger.warning("vclt-gate: cannot write request (#{inspect(reason)}) — failing closed")
        {:error, :gate_failed}
    end
  end

  defp await_gate(path, request) do
    task = Task.async(fn -> invoke_gate(path, request) end)

    case Task.yield(task, @gate_timeout_ms) do
      {:ok, result} ->
        result

      nil ->
        Task.shutdown(task, :brutal_kill)
        Logger.warning("vclt-gate: timed out after #{@gate_timeout_ms}ms — failing closed")
        {:error, :gate_failed}
    end
  end

  # The request goes in a private file (`VeriSim.PrivateTempFile`), the gate's
  # `--input <path>` transport (vcl-ut `docs/vclt-gate-contract.adoc`
  # §"Transport").
  defp invoke_gate(path, request) do
    try do
      # No shell: `path` is the executable and `--input` and `request` are
      # argv entries, never shell words, so neither `VERISIM_VCLT_GATE` nor the
      # statement can smuggle metacharacters. `System.cmd/3` raises
      # `ErlangError` when the executable is missing or not runnable; the
      # `rescue` turns that into the documented fail-closed result.
      {output, exit_code} = System.cmd(path, ["--input", request], stderr_to_stdout: false)

      handle_gate_result(output, exit_code)
    rescue
      e ->
        Logger.warning("vclt-gate: invocation error: #{Exception.message(e)} — failing closed")
        {:error, :gate_failed}
    end
  end

  defp handle_gate_result(output, 0) do
    case Jason.decode(output) do
      {:ok, %{"certified_level" => level}} when is_integer(level) and level in 0..10 ->
        Logger.debug("vclt-gate: admitted at level #{level}")
        {:admit, level}

      _ ->
        Logger.debug("vclt-gate: exit 0 (admitted, no level detail)")
        {:admit, nil}
    end
  end

  defp handle_gate_result(output, 1) do
    reasons = extract_reasons(output)
    Logger.info("vclt-gate: rejected — #{Enum.join(reasons, "; ")}")
    {:reject, reasons}
  end

  defp handle_gate_result(_output, code) do
    Logger.warning("vclt-gate: exit #{code} — failing closed")
    {:error, :gate_failed}
  end

  defp extract_reasons(output) do
    case Jason.decode(output) do
      {:ok, %{"levels" => levels}} when is_list(levels) ->
        failed =
          levels
          |> Enum.filter(fn l -> l["status"] == "fail" end)
          |> Enum.map(fn l ->
            "#{l["name"]} (L#{l["level"]}): #{l["reason"] || "rejected"}"
          end)

        if failed == [], do: ["inadmissible (no detail)"], else: failed

      {:ok, %{"error" => msg}} ->
        ["#{msg}"]

      _ ->
        ["inadmissible (gate response unparseable: #{String.slice(output, 0, 100)})"]
    end
  end
end
