# SPDX-License-Identifier: MPL-2.0

defmodule VeriSim.Query.VCLProofCertificate do
  @moduledoc """
  VCL-DT proof certificates: signed, bound, and fail-closed.

  After the executor verifies a query's proof obligations it can issue a
  certificate per obligation. A certificate is an Ed25519 signature by this
  deployment's certifier key over a fixed message that binds the proof to the
  statement, schema, certified safety level and entity it was verified for.

  ## Trust model (stated, not hidden)

  This is *trusted-certifier attestation*, the same model as vcl-ut's Tier-2
  attestation (`ffi/rust/attest/ATTESTATION-FORMAT.adoc`). A verifier
  **trusts** that the private key is held only by a genuine VeriSimDB
  certifier and that the certifier verified the proof before signing. Given
  that, a certificate is *unforgeable* and *bound*: it cannot be fabricated
  without the key, moved to another statement, schema or entity, or have its
  level raised. It is **not** a re-checkable proof and does not claim to be.

  ## Signed message (145 bytes, fixed)

  | Field                  | Bytes | Content                                         |
  |------------------------|-------|-------------------------------------------------|
  | `DOMAIN`               | 16    | `"VSDB-PCERT-v1\\0\\0\\0"`                         |
  | `sha256(statement)`    | 32    | the statement source text, UTF-8                |
  | `sha256(schema)`       | 32    | the schema sent to the gate, canonical ETF      |
  | `level`                | 1     | the gate's certified level, `0..10`             |
  | `sha256(entity_id)`    | 32    | the entity the proof is about                   |
  | `sha256(body)`         | 32    | type, obligation, witness, timestamp, canonical |

  `signature = Ed25519_sign(certifier_sk, message)`, detached, 64 bytes.

  The layout follows vcl-ut's `VCLT-ATTEST-v1` (domain separation, SHA-256 of
  each bound component, one level byte, detached Ed25519). It is a sibling
  format with its own `DOMAIN`, not the same bytes: vcl-ut hashes its `VCLW`
  / `VCLS` wire encodings, which this layer does not produce, and has no
  entity or proof-body field. Any change to this layout bumps `DOMAIN`.

  "Canonical ETF" is `:erlang.term_to_binary(term, [:deterministic])`.

  ## Keys are never in this process or this repository

  Signing is delegated to an external signer command, the same subprocess
  seam as `vclt-gate`:

      $VERISIM_CERT_SIGNER --input <path>

  `<path>` holds the raw 145-byte message in a private file. The signer
  exits 0 and prints the base64 of the 64-byte signature on stdout. Any other
  exit status, a timeout, or malformed output means **no certificate**.
  `scripts/cert-signer-openssl.sh` is a reference signer; a vault or HSM
  client can take its place.

  Verification needs only the public key: `VERISIM_CERT_PUBLIC_KEY`, the
  base64 of the 32-byte Ed25519 public key. The minting side checks every
  signature it gets back against that key, so a misconfigured signer cannot
  issue certificates that will not verify.

  ## Fail-closed minting

  No certificate is issued unless all of these hold: a level `0..10` was
  certified by the gate, the statement text and entity id are present, the
  signer produced a signature, and that signature verifies under the
  configured public key. "No level established" is never signed.

  ## Privacy

  A certificate carries digests of the statement and schema, not their text.
  The witness fields are structural (`octad_id`, `drift_score`, …).

  ## Usage

      binding = %{statement: text, schema: %{}, level: 6, entity_id: "entity-001"}
      {:ok, cert} = VCLProofCertificate.generate_certificate(obligation, witness, binding)
      :ok = VCLProofCertificate.verify_certificate(cert)

      # Also check the certificate is for what you think it is for:
      :ok = VCLProofCertificate.verify_certificate(cert, expect: binding)
  """

  require Logger

  @domain "VSDB-PCERT-v1" <> <<0, 0, 0>>
  @scheme "VSDB-PCERT-v1"
  @signer_timeout_ms 5_000

  @type binding :: %{
          statement: String.t(),
          schema: map(),
          level: 0..10,
          entity_id: String.t()
        }

  @doc """
  Issue a certificate for a verified proof obligation.

  ## Parameters

  - `obligation` — proof obligation map (must have a `:type`)
  - `witness` — witness data map gathered while verifying the proof
  - `binding` — what the certificate is bound to: `:statement` (source text),
    `:schema` (map, as sent to the gate), `:level` (the gate's certified level,
    `0..10`) and `:entity_id`

  ## Options

  - `:signer` — `(message -> {:ok, signature} | {:error, reason})`, replacing
    the `VERISIM_CERT_SIGNER` command
  - `:public_key` — 32-byte Ed25519 public key, replacing
    `VERISIM_CERT_PUBLIC_KEY`

  ## Returns

  - `{:ok, certificate}`
  - `{:error, :level_not_certified}` — no level `0..10` to bind
  - `{:error, {:invalid_binding, field}}` — a binding field is missing
  - `{:error, :signer_unavailable}` — no signer, or it failed
  - `{:error, :verification_key_unavailable}` — no public key to check against
  - `{:error, :invalid_signature}` — the signer's output does not verify
  - `{:error, {:invalid_obligation, _}}` / `{:error, {:invalid_arguments, _}}`
  """
  def generate_certificate(obligation, witness, binding, opts \\ [])

  def generate_certificate(obligation, witness, binding, opts)
      when is_map(obligation) and is_map(witness) and is_map(binding) do
    proof_type = obligation[:type] || obligation["type"]

    with :ok <- check_type(proof_type),
         {:ok, bound} <- normalise_binding(binding),
         {:ok, public_key} <- public_key(opts) do
      unsigned = %{
        scheme: @scheme,
        type: proof_type,
        obligation: obligation,
        witness: witness,
        timestamp: DateTime.utc_now(),
        binding: bound
      }

      message = message(unsigned)

      with {:ok, signature} <- sign(message, opts),
           :ok <- check_signature(message, signature, public_key) do
        {:ok, Map.put(unsigned, :signature, signature)}
      end
    end
  end

  def generate_certificate(_obligation, _witness, _binding, _opts) do
    {:error, {:invalid_arguments, "Obligation, witness and binding must all be maps"}}
  end

  @doc """
  Verify a certificate's signature under the certifier's public key.

  ## Options

  - `:public_key` — 32-byte Ed25519 public key, replacing
    `VERISIM_CERT_PUBLIC_KEY`
  - `:expect` — a map with any of `:statement`, `:schema`, `:level`,
    `:entity_id`; each given field must match what the certificate is bound
    to, so a genuine certificate for something else is rejected

  ## Returns

  - `:ok` — signed by the certifier, and bound as expected
  - `{:error, :invalid_signature}` — not signed by the certifier, or altered
  - `{:error, {:binding_mismatch, field}}` — genuine, but for something else
  - `{:error, :verification_key_unavailable}` — no public key configured
  - `{:error, :malformed_certificate}` — not a certificate of this scheme
  """
  def verify_certificate(certificate, opts \\ [])

  def verify_certificate(
        %{
          scheme: @scheme,
          obligation: obligation,
          witness: witness,
          timestamp: %DateTime{},
          binding: %{statement_sha256: st, schema_sha256: sc, level: level, entity_id: entity_id},
          signature: signature
        } = certificate,
        opts
      )
      when is_map(obligation) and is_map(witness) and is_binary(signature) and
             byte_size(signature) == 64 and is_binary(st) and byte_size(st) == 32 and
             is_binary(sc) and byte_size(sc) == 32 and is_integer(level) and level in 0..10 and
             is_binary(entity_id) and is_map_key(certificate, :type) do
    with {:ok, public_key} <- public_key(opts),
         :ok <- check_signature(message(certificate), signature, public_key) do
      check_expected(certificate.binding, Keyword.get(opts, :expect, %{}))
    end
  end

  def verify_certificate(_certificate, _opts), do: {:error, :malformed_certificate}

  @doc """
  Issue certificates for a batch of `{obligation, witness}` pairs, all bound
  to the same `binding`. Stops at the first failure.
  """
  def generate_batch(pairs, binding, opts \\ []) when is_list(pairs) do
    Enum.reduce_while(pairs, {:ok, []}, fn {obligation, witness}, {:ok, acc} ->
      case generate_certificate(obligation, witness, binding, opts) do
        {:ok, cert} -> {:cont, {:ok, acc ++ [cert]}}
        {:error, _} = err -> {:halt, err}
      end
    end)
  end

  @doc """
  Verify a batch of certificates. Returns `:ok` only if all pass; otherwise
  `{:error, {:batch_failure, index, reason}}` for the first that does not.
  """
  def verify_batch(certificates, opts \\ []) when is_list(certificates) do
    certificates
    |> Enum.with_index()
    |> Enum.reduce_while(:ok, fn {cert, index}, :ok ->
      case verify_certificate(cert, opts) do
        :ok -> {:cont, :ok}
        {:error, reason} -> {:halt, {:error, {:batch_failure, index, reason}}}
      end
    end)
  end

  @doc """
  The 145-byte message a certificate's signature covers.

  Public so that a verifier in another language, or a signer's own tests, can
  be checked against it.
  """
  def message(%{
        type: type,
        obligation: obligation,
        witness: witness,
        timestamp: %DateTime{} = timestamp,
        binding: %{statement_sha256: st, schema_sha256: sc, level: level, entity_id: entity_id}
      }) do
    body = canonical({type, obligation, witness, DateTime.to_iso8601(timestamp)})

    message = @domain <> st <> sc <> <<level::8>> <> sha256(entity_id) <> sha256(body)
    145 = byte_size(message)
    message
  end

  # ---------------------------------------------------------------------------
  # Private: binding
  # ---------------------------------------------------------------------------

  defp check_type(nil), do: {:error, {:invalid_obligation, "Obligation must have a :type field"}}
  defp check_type(_type), do: :ok

  defp normalise_binding(binding) do
    statement = binding[:statement]
    schema = Map.get(binding, :schema, %{})
    level = binding[:level]
    entity_id = binding[:entity_id]

    cond do
      not (is_integer(level) and level in 0..10) ->
        {:error, :level_not_certified}

      not (is_binary(statement) and statement != "") ->
        {:error, {:invalid_binding, :statement}}

      not is_map(schema) ->
        {:error, {:invalid_binding, :schema}}

      not (is_binary(entity_id) and entity_id != "") ->
        {:error, {:invalid_binding, :entity_id}}

      true ->
        {:ok,
         %{
           statement_sha256: sha256(statement),
           schema_sha256: sha256(canonical(schema)),
           level: level,
           entity_id: entity_id
         }}
    end
  end

  defp check_expected(bound, expected) when is_map(expected) do
    checks = [
      statement: fn v -> is_binary(v) and sha256(v) == bound.statement_sha256 end,
      schema: fn v -> is_map(v) and sha256(canonical(v)) == bound.schema_sha256 end,
      level: fn v -> v == bound.level end,
      entity_id: fn v -> v == bound.entity_id end
    ]

    Enum.find_value(checks, :ok, fn {field, matches?} ->
      case Map.fetch(expected, field) do
        {:ok, value} -> if matches?.(value), do: nil, else: {:error, {:binding_mismatch, field}}
        :error -> nil
      end
    end)
  end

  defp check_expected(_bound, _expected), do: {:error, :malformed_certificate}

  # ---------------------------------------------------------------------------
  # Private: crypto
  # ---------------------------------------------------------------------------

  defp sha256(binary), do: :crypto.hash(:sha256, binary)

  defp canonical(term), do: :erlang.term_to_binary(term, [:deterministic])

  defp check_signature(message, signature, public_key)
       when is_binary(signature) and byte_size(signature) == 64 do
    if :crypto.verify(:eddsa, :none, message, signature, [public_key, :ed25519]) do
      :ok
    else
      {:error, :invalid_signature}
    end
  rescue
    _ -> {:error, :invalid_signature}
  end

  defp check_signature(_message, _signature, _public_key), do: {:error, :invalid_signature}

  defp public_key(opts) do
    case Keyword.fetch(opts, :public_key) do
      {:ok, key} when is_binary(key) and byte_size(key) == 32 ->
        {:ok, key}

      {:ok, _} ->
        {:error, :verification_key_unavailable}

      :error ->
        with value when value not in [nil, ""] <- System.get_env("VERISIM_CERT_PUBLIC_KEY"),
             {:ok, key} when byte_size(key) == 32 <- Base.decode64(String.trim(value)) do
          {:ok, key}
        else
          _ -> {:error, :verification_key_unavailable}
        end
    end
  end

  # ---------------------------------------------------------------------------
  # Private: signer
  # ---------------------------------------------------------------------------

  defp sign(message, opts) do
    case Keyword.fetch(opts, :signer) do
      {:ok, signer} when is_function(signer, 1) ->
        case signer.(message) do
          {:ok, signature} when is_binary(signature) -> {:ok, signature}
          _ -> {:error, :signer_unavailable}
        end

      {:ok, _} ->
        {:error, :signer_unavailable}

      :error ->
        case System.get_env("VERISIM_CERT_SIGNER") do
          value when value in [nil, ""] -> {:error, :signer_unavailable}
          path -> run_signer(path, message)
        end
    end
  end

  defp run_signer(path, message) do
    case VeriSim.PrivateTempFile.with_file("verisim-cert-", "message.bin", message, fn file ->
           await_signer(path, file)
         end) do
      {:ok, result} ->
        result

      {:error, reason} ->
        Logger.warning("cert-signer: cannot write message (#{inspect(reason)}); no certificate")
        {:error, :signer_unavailable}
    end
  end

  defp await_signer(path, file) do
    task = Task.async(fn -> invoke_signer(path, file) end)

    case Task.yield(task, @signer_timeout_ms) do
      {:ok, result} ->
        result

      nil ->
        Task.shutdown(task, :brutal_kill)
        Logger.warning("cert-signer: timed out after #{@signer_timeout_ms}ms; no certificate")
        {:error, :signer_unavailable}
    end
  end

  # No shell: `path` is the executable and the rest are argv entries.
  # `System.cmd/3` raises when the executable is missing or not runnable.
  defp invoke_signer(path, file) do
    case System.cmd(path, ["--input", file], stderr_to_stdout: false) do
      {output, 0} ->
        case Base.decode64(String.trim(output)) do
          {:ok, signature} when byte_size(signature) == 64 ->
            {:ok, signature}

          _ ->
            Logger.warning("cert-signer: exit 0 but no 64-byte signature; no certificate")
            {:error, :signer_unavailable}
        end

      {_output, code} ->
        Logger.warning("cert-signer: exit #{code}; no certificate")
        {:error, :signer_unavailable}
    end
  rescue
    e ->
      Logger.warning("cert-signer: invocation error: #{Exception.message(e)}; no certificate")
      {:error, :signer_unavailable}
  end
end
