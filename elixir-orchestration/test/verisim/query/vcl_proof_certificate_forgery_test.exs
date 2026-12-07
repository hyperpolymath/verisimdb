# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Query.VCLProofCertificateForgeryTest do
  @moduledoc """
  A proof certificate must be authentic and bound, not merely intact.

  The forger here never holds the certifier's private key. It knows what is
  public: the certificate layout, the digest construction in this module's
  source, and the certifier's public key. If a certificate built from that
  verifies, the certificate proves nothing about who issued it or what for.
  """

  # Mutates the process-global environment.
  use ExUnit.Case, async: false

  alias VeriSim.Query.VCLProofCertificate
  alias VeriSim.Test.CertKeys

  @obligation %{type: :existence, witness_fields: ["octad_id"], description: "forged"}
  @witness %{"octad_id" => "entity-that-was-never-checked"}

  setup do
    # The genuine certifier's key pair, made for this test run and never
    # stored. Only the public half is configured, as on a verifying node.
    certifier = CertKeys.certifier()
    System.put_env("VERISIM_CERT_PUBLIC_KEY", Base.encode64(certifier.public))
    on_exit(fn -> System.delete_env("VERISIM_CERT_PUBLIC_KEY") end)
    %{certifier: certifier}
  end

  test "a certificate minted with no secret does not verify" do
    timestamp = DateTime.utc_now()

    # The unkeyed construction, reproduced from the published source.
    hash =
      :crypto.hash(
        :sha256,
        :erlang.term_to_binary(@obligation) <>
          :erlang.term_to_binary(@witness) <>
          :erlang.term_to_binary(timestamp)
      )

    forged = %{
      type: :existence,
      obligation: @obligation,
      witness: @witness,
      timestamp: timestamp,
      hash: hash
    }

    refute VCLProofCertificate.verify_certificate(forged) == :ok,
           "a certificate forged without any key verified as genuine"

    refute VCLProofCertificate.verify_batch([forged]) == :ok,
           "a forged certificate passed batch verification"
  end

  test "a certificate signed with the forger's own key does not verify" do
    forger = CertKeys.certifier()

    # Well-formed in every respect; the only thing wrong is who signed it.
    {:ok, forged} =
      VCLProofCertificate.generate_certificate(
        @obligation,
        @witness,
        CertKeys.binding("entity-that-was-never-checked", 10),
        forger.opts
      )

    assert {:error, :invalid_signature} = VCLProofCertificate.verify_certificate(forged)

    assert {:error, {:batch_failure, 0, :invalid_signature}} =
             VCLProofCertificate.verify_batch([forged])
  end

  describe "a genuine certificate" do
    setup %{certifier: certifier} do
      binding = CertKeys.binding("entity-001", 4)

      {:ok, cert} =
        VCLProofCertificate.generate_certificate(
          %{type: :existence, contract: "entity-001"},
          %{"octad_id" => "entity-001"},
          binding,
          certifier.opts
        )

      assert :ok = VCLProofCertificate.verify_certificate(cert)
      assert :ok = VCLProofCertificate.verify_certificate(cert, expect: binding)
      %{cert: cert, binding: binding}
    end

    test "cannot have its level raised", %{cert: cert} do
      escalated = put_in(cert.binding.level, 10)
      assert {:error, :invalid_signature} = VCLProofCertificate.verify_certificate(escalated)
    end

    test "cannot be moved to another entity", %{cert: cert} do
      moved = put_in(cert.binding.entity_id, "entity-002")
      assert {:error, :invalid_signature} = VCLProofCertificate.verify_certificate(moved)
    end

    test "cannot be moved to another statement or schema", %{cert: cert} do
      other = :crypto.hash(:sha256, "DELETE HEXAD entity-001")

      for field <- [:statement_sha256, :schema_sha256] do
        moved = put_in(cert.binding[field], other)
        assert {:error, :invalid_signature} = VCLProofCertificate.verify_certificate(moved)
      end
    end

    test "is rejected when presented for something it was not issued for", %{
      cert: cert,
      binding: binding
    } do
      # Unaltered, so the signature is good; the verifier names what it expects.
      for {field, value} <- [
            statement: "SELECT * FROM HEXAD 'entity-002'",
            schema: %{"graph" => %{"fields" => []}},
            level: 10,
            entity_id: "entity-002"
          ] do
        assert {:error, {:binding_mismatch, ^field}} =
                 VCLProofCertificate.verify_certificate(cert, expect: %{binding | field => value})
      end
    end

    test "cannot have its signature reused on another certificate", %{
      cert: cert,
      certifier: certifier
    } do
      {:ok, second} =
        VCLProofCertificate.generate_certificate(
          %{type: :provenance, contract: "entity-001"},
          %{"chain_length" => 5},
          CertKeys.binding("entity-001", 4),
          certifier.opts
        )

      spliced = %{second | signature: cert.signature}
      assert {:error, :invalid_signature} = VCLProofCertificate.verify_certificate(spliced)
    end

    test "does not verify under a different public key", %{cert: cert} do
      other = CertKeys.certifier()

      assert {:error, :invalid_signature} =
               VCLProofCertificate.verify_certificate(cert, public_key: other.public)
    end
  end
end
