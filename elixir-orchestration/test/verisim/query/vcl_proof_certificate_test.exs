# SPDX-License-Identifier: MPL-2.0

defmodule VeriSim.Query.VCLProofCertificateTest do
  @moduledoc """
  Tests for VCL-DT proof certificate generation and verification.

  Verifies that:
  1. Certificates are issued with the right structure and an Ed25519 signature
  2. Valid certificates pass verification
  3. Altered certificates fail verification
  4. Issuing is fail-closed: no level, entity, signer or public key, no certificate
  5. Batch issuing and verification work correctly
  6. Edge cases (missing type, non-map args) are handled gracefully

  Forgery and transplant attempts are in `vcl_proof_certificate_forgery_test.exs`.
  Keys are generated per test by `VeriSim.Test.CertKeys`; none is stored.
  """

  use ExUnit.Case, async: true

  alias VeriSim.Query.VCLProofCertificate
  alias VeriSim.Test.CertKeys

  setup do
    %{certifier: CertKeys.certifier(), binding: CertKeys.binding()}
  end

  # ---------------------------------------------------------------------------
  # Fixtures
  # ---------------------------------------------------------------------------

  defp existence_obligation do
    %{
      type: :existence,
      proofType: "EXISTENCE",
      contract: "entity-001",
      contractName: "entity-001",
      witness_fields: ["octad_id", "timestamp", "modality_count"],
      circuit: "existence-proof-v1",
      estimated_time_ms: 50,
      required_modalities: []
    }
  end

  defp existence_witness do
    %{
      "octad_id" => "entity-001",
      "timestamp" => "2026-02-28T12:00:00Z",
      "modality_count" => 8
    }
  end

  defp provenance_obligation do
    %{
      type: :provenance,
      proofType: "PROVENANCE",
      contract: "entity-002",
      contractName: "entity-002",
      witness_fields: ["chain_hash", "chain_length", "origin", "actor_trail"],
      circuit: "provenance-proof-v1",
      estimated_time_ms: 300,
      required_modalities: [:provenance]
    }
  end

  defp provenance_witness do
    %{
      "chain_hash" => "abc123def456",
      "chain_length" => 5,
      "origin" => "import-pipeline",
      "actor_trail" => ["ingester", "normalizer", "validator"]
    }
  end

  # ---------------------------------------------------------------------------
  # Test: Certificate generation
  # ---------------------------------------------------------------------------

  describe "generate_certificate/4" do
    test "produces a certificate with all required fields", %{certifier: c, binding: b} do
      {:ok, cert} =
        VCLProofCertificate.generate_certificate(
          existence_obligation(),
          existence_witness(),
          b,
          c.opts
        )

      assert cert.scheme == "VSDB-PCERT-v1"
      assert cert.type == :existence
      assert cert.obligation == existence_obligation()
      assert cert.witness == existence_witness()
      assert %DateTime{} = cert.timestamp
      # Ed25519 signature = 64 bytes
      assert byte_size(cert.signature) == 64

      assert cert.binding == %{
               statement_sha256: :crypto.hash(:sha256, b.statement),
               schema_sha256:
                 :crypto.hash(:sha256, :erlang.term_to_binary(%{}, [:deterministic])),
               level: 6,
               entity_id: "entity-001"
             }
    end

    test "the signed message is 145 bytes and starts with the domain", %{certifier: c, binding: b} do
      {:ok, cert} =
        VCLProofCertificate.generate_certificate(
          existence_obligation(),
          existence_witness(),
          b,
          c.opts
        )

      message = VCLProofCertificate.message(cert)
      assert byte_size(message) == 145
      assert binary_part(message, 0, 16) == "VSDB-PCERT-v1" <> <<0, 0, 0>>
      assert :binary.at(message, 80) == 6
    end

    test "the certificate carries no statement text and no key material", %{
      certifier: c,
      binding: b
    } do
      {:ok, cert} =
        VCLProofCertificate.generate_certificate(
          existence_obligation(),
          existence_witness(),
          b,
          c.opts
        )

      dump = :erlang.term_to_binary(cert)
      assert :binary.match(dump, b.statement) == :nomatch
      assert :binary.match(dump, c.secret) == :nomatch
    end

    test "rejects obligation without :type field", %{certifier: c, binding: b} do
      bad_obligation = %{proofType: "EXISTENCE", contract: "x"}

      assert {:error, {:invalid_obligation, _}} =
               VCLProofCertificate.generate_certificate(bad_obligation, %{}, b, c.opts)
    end

    test "rejects non-map arguments", %{certifier: c, binding: b} do
      assert {:error, {:invalid_arguments, _}} =
               VCLProofCertificate.generate_certificate("not a map", %{}, b, c.opts)

      assert {:error, {:invalid_arguments, _}} =
               VCLProofCertificate.generate_certificate(
                 %{type: :existence},
                 "not a map",
                 b,
                 c.opts
               )

      assert {:error, {:invalid_arguments, _}} =
               VCLProofCertificate.generate_certificate(%{type: :existence}, %{}, nil, c.opts)
    end
  end

  # ---------------------------------------------------------------------------
  # Test: Fail-closed issuing
  # ---------------------------------------------------------------------------

  describe "generate_certificate/4 issues nothing when" do
    test "no level was certified", %{certifier: c, binding: b} do
      for level <- [nil, -1, 11, :uncertified, "6"] do
        assert {:error, :level_not_certified} =
                 VCLProofCertificate.generate_certificate(
                   existence_obligation(),
                   existence_witness(),
                   %{b | level: level},
                   c.opts
                 )
      end

      assert {:error, :level_not_certified} =
               VCLProofCertificate.generate_certificate(
                 existence_obligation(),
                 existence_witness(),
                 Map.delete(b, :level),
                 c.opts
               )
    end

    test "the statement or entity id is missing", %{certifier: c, binding: b} do
      for {field, value} <- [statement: nil, statement: "", entity_id: nil, entity_id: ""] do
        assert {:error, {:invalid_binding, ^field}} =
                 VCLProofCertificate.generate_certificate(
                   existence_obligation(),
                   existence_witness(),
                   Map.put(b, field, value),
                   c.opts
                 )
      end
    end

    test "there is no signer", %{certifier: c, binding: b} do
      # No :signer option and VERISIM_CERT_SIGNER is not set in the test run.
      assert System.get_env("VERISIM_CERT_SIGNER") in [nil, ""]

      assert {:error, :signer_unavailable} =
               VCLProofCertificate.generate_certificate(
                 existence_obligation(),
                 existence_witness(),
                 b,
                 public_key: c.public
               )
    end

    test "the signer fails", %{certifier: c, binding: b} do
      assert {:error, :signer_unavailable} =
               VCLProofCertificate.generate_certificate(
                 existence_obligation(),
                 existence_witness(),
                 b,
                 signer: fn _message -> {:error, :vault_sealed} end,
                 public_key: c.public
               )
    end

    test "there is no public key to check the signer against", %{certifier: c, binding: b} do
      assert System.get_env("VERISIM_CERT_PUBLIC_KEY") in [nil, ""]

      assert {:error, :verification_key_unavailable} =
               VCLProofCertificate.generate_certificate(
                 existence_obligation(),
                 existence_witness(),
                 b,
                 Keyword.delete(c.opts, :public_key)
               )
    end

    test "the signer signs with a key other than the configured one", %{certifier: c, binding: b} do
      other = CertKeys.certifier()

      assert {:error, :invalid_signature} =
               VCLProofCertificate.generate_certificate(
                 existence_obligation(),
                 existence_witness(),
                 b,
                 signer: other.opts[:signer],
                 public_key: c.public
               )
    end
  end

  # ---------------------------------------------------------------------------
  # Test: Certificate verification
  # ---------------------------------------------------------------------------

  describe "verify_certificate/2" do
    setup %{certifier: c, binding: b} do
      {:ok, cert} =
        VCLProofCertificate.generate_certificate(
          existence_obligation(),
          existence_witness(),
          b,
          c.opts
        )

      %{cert: cert}
    end

    test "valid certificate passes verification", %{certifier: c, cert: cert, binding: b} do
      assert :ok = VCLProofCertificate.verify_certificate(cert, public_key: c.public)
      assert :ok = VCLProofCertificate.verify_certificate(cert, public_key: c.public, expect: b)
    end

    test "altered obligation fails", %{certifier: c, cert: cert} do
      tampered = %{cert | obligation: %{cert.obligation | type: :integrity}}

      assert {:error, :invalid_signature} =
               VCLProofCertificate.verify_certificate(tampered, public_key: c.public)
    end

    test "altered witness fails", %{certifier: c, cert: cert} do
      tampered = %{cert | witness: %{"octad_id" => "evil-entity"}}

      assert {:error, :invalid_signature} =
               VCLProofCertificate.verify_certificate(tampered, public_key: c.public)
    end

    test "altered timestamp fails", %{certifier: c, cert: cert} do
      tampered = %{cert | timestamp: DateTime.add(cert.timestamp, 1, :second)}

      assert {:error, :invalid_signature} =
               VCLProofCertificate.verify_certificate(tampered, public_key: c.public)
    end

    test "no public key configured fails", %{cert: cert} do
      assert {:error, :verification_key_unavailable} =
               VCLProofCertificate.verify_certificate(cert)
    end

    test "malformed certificate returns error", %{certifier: c, cert: cert} do
      opts = [public_key: c.public]
      assert {:error, :malformed_certificate} = VCLProofCertificate.verify_certificate(%{}, opts)
      assert {:error, :malformed_certificate} = VCLProofCertificate.verify_certificate(nil, opts)

      assert {:error, :malformed_certificate} =
               VCLProofCertificate.verify_certificate("not a cert", opts)

      assert {:error, :malformed_certificate} =
               VCLProofCertificate.verify_certificate(Map.delete(cert, :signature), opts)

      assert {:error, :malformed_certificate} =
               VCLProofCertificate.verify_certificate(%{cert | scheme: "VSDB-PCERT-v0"}, opts)
    end
  end

  # ---------------------------------------------------------------------------
  # Test: Batch operations
  # ---------------------------------------------------------------------------

  describe "generate_batch/3 and verify_batch/2" do
    test "batch generation produces certificates for all pairs", %{certifier: c, binding: b} do
      pairs = [
        {existence_obligation(), existence_witness()},
        {provenance_obligation(), provenance_witness()}
      ]

      {:ok, certs} = VCLProofCertificate.generate_batch(pairs, b, c.opts)
      assert length(certs) == 2
      assert Enum.at(certs, 0).type == :existence
      assert Enum.at(certs, 1).type == :provenance

      # All certificates should verify
      assert :ok = VCLProofCertificate.verify_batch(certs, public_key: c.public)
    end

    test "batch generation is all-or-nothing", %{certifier: c, binding: b} do
      pairs = [
        {existence_obligation(), existence_witness()},
        {%{proofType: "NO-TYPE"}, %{}}
      ]

      assert {:error, {:invalid_obligation, _}} =
               VCLProofCertificate.generate_batch(pairs, b, c.opts)
    end

    test "batch verification fails with index on altered certificate", %{
      certifier: c,
      binding: b
    } do
      pairs = [
        {existence_obligation(), existence_witness()},
        {provenance_obligation(), provenance_witness()}
      ]

      {:ok, certs} = VCLProofCertificate.generate_batch(pairs, b, c.opts)

      # Tamper with the second certificate
      tampered_second = %{Enum.at(certs, 1) | witness: %{"chain_hash" => "tampered"}}
      tampered_batch = List.replace_at(certs, 1, tampered_second)

      assert {:error, {:batch_failure, 1, :invalid_signature}} =
               VCLProofCertificate.verify_batch(tampered_batch, public_key: c.public)
    end
  end
end
