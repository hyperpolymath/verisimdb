# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Query.VCLProofCertificateSignerTest do
  @moduledoc """
  The external signer seam (`VERISIM_CERT_SIGNER`), end to end.

  The first group drives the reference signer `scripts/cert-signer-openssl.sh`
  with a key that `openssl genpkey` writes into the test's temp directory, so
  the private key never enters the BEAM or the repository. The second group
  uses stub signers to show that every way a signer can fail yields no
  certificate.
  """

  # Mutates the process-global environment.
  use ExUnit.Case, async: false

  alias VeriSim.Query.VCLProofCertificate
  alias VeriSim.Test.CertKeys

  @reference_signer Path.expand("../../../../scripts/cert-signer-openssl.sh", __DIR__)
  @obligation %{type: :existence, contract: "entity-001"}
  @witness %{"octad_id" => "entity-001"}

  setup do
    on_exit(fn ->
      for name <- ~w(VERISIM_CERT_SIGNER VERISIM_CERT_SIGNER_KEY_FILE VERISIM_CERT_PUBLIC_KEY) do
        System.delete_env(name)
      end
    end)
  end

  defp openssl!(args) do
    {output, 0} = System.cmd("openssl", args, stderr_to_stdout: true)
    output
  end

  # Generate a key pair with openssl; return the raw 32-byte public key.
  defp provision_key(tmp) do
    key_file = Path.join(tmp, "certifier.pem")
    der_file = Path.join(tmp, "certifier.pub.der")
    openssl!(["genpkey", "-algorithm", "ed25519", "-out", key_file])
    openssl!(["pkey", "-in", key_file, "-pubout", "-outform", "DER", "-out", der_file])
    der = File.read!(der_file)
    # An Ed25519 SubjectPublicKeyInfo ends with the 32-byte key.
    {key_file, binary_part(der, byte_size(der) - 32, 32)}
  end

  defp stub_signer(tmp, name, body) do
    path = Path.join(tmp, name)
    File.write!(path, "#!/bin/sh\n" <> body <> "\n")
    File.chmod!(path, 0o755)
    System.put_env("VERISIM_CERT_SIGNER", path)
    path
  end

  describe "the reference openssl signer" do
    @describetag :tmp_dir

    setup %{tmp_dir: tmp} do
      {key_file, public} = provision_key(tmp)
      System.put_env("VERISIM_CERT_SIGNER", @reference_signer)
      System.put_env("VERISIM_CERT_SIGNER_KEY_FILE", key_file)
      System.put_env("VERISIM_CERT_PUBLIC_KEY", Base.encode64(public))
      %{public: public, key_file: key_file}
    end

    test "issues a certificate that verifies from the environment alone" do
      binding = CertKeys.binding()

      assert {:ok, cert} =
               VCLProofCertificate.generate_certificate(@obligation, @witness, binding)

      assert :ok = VCLProofCertificate.verify_certificate(cert, expect: binding)

      escalated = put_in(cert.binding.level, 10)
      assert {:error, :invalid_signature} = VCLProofCertificate.verify_certificate(escalated)
    end

    test "leaves no message file behind" do
      before = Path.wildcard(Path.join(System.tmp_dir!(), "verisim-cert-*"))

      assert {:ok, _cert} =
               VCLProofCertificate.generate_certificate(@obligation, @witness, CertKeys.binding())

      assert Path.wildcard(Path.join(System.tmp_dir!(), "verisim-cert-*")) == before
    end

    test "refuses to sign anything that is not a VSDB-PCERT-v1 message", %{tmp_dir: tmp} do
      # Same length, different domain: the signer must not be a signing oracle
      # for another protocol's messages.
      foreign = Path.join(tmp, "foreign.bin")
      File.write!(foreign, "VCLT-ATTEST-v1" <> <<0, 0>> <> :binary.copy(<<7>>, 129))

      assert {_out, 1} =
               System.cmd(@reference_signer, ["--input", foreign], stderr_to_stdout: true)

      short = Path.join(tmp, "short.bin")
      File.write!(short, "VSDB-PCERT-v1" <> <<0, 0, 0>>)
      assert {_out, 1} = System.cmd(@reference_signer, ["--input", short], stderr_to_stdout: true)

      assert {_out, 2} = System.cmd(@reference_signer, [foreign], stderr_to_stdout: true)
    end

    test "without its key file it signs nothing, so nothing is issued" do
      System.delete_env("VERISIM_CERT_SIGNER_KEY_FILE")

      assert {:error, :signer_unavailable} =
               VCLProofCertificate.generate_certificate(@obligation, @witness, CertKeys.binding())
    end

    test "a signer holding a different key cannot issue for this deployment", %{tmp_dir: tmp} do
      other_dir = Path.join(tmp, "other")
      File.mkdir_p!(other_dir)
      {other_key, _other_public} = provision_key(other_dir)
      System.put_env("VERISIM_CERT_SIGNER_KEY_FILE", other_key)

      assert {:error, :invalid_signature} =
               VCLProofCertificate.generate_certificate(@obligation, @witness, CertKeys.binding())
    end
  end

  describe "a signer that fails" do
    @describetag :tmp_dir

    setup do
      System.put_env("VERISIM_CERT_PUBLIC_KEY", Base.encode64(CertKeys.certifier().public))
      :ok
    end

    for {name, body} <- [
          {"exits non-zero", "exit 1"},
          {"prints nothing", "exit 0"},
          {"prints something that is not base64", "echo 'not a signature!'"},
          {"prints a short signature", "printf 'AAAA\\n'"}
        ] do
      test "#{name}: no certificate", %{tmp_dir: tmp} do
        stub_signer(tmp, "signer", unquote(body))

        assert {:error, :signer_unavailable} =
                 VCLProofCertificate.generate_certificate(
                   @obligation,
                   @witness,
                   CertKeys.binding()
                 )
      end
    end

    test "is missing: no certificate" do
      System.put_env("VERISIM_CERT_SIGNER", "/nonexistent/cert-signer")

      assert {:error, :signer_unavailable} =
               VCLProofCertificate.generate_certificate(@obligation, @witness, CertKeys.binding())
    end

    test "is not configured: no certificate" do
      System.delete_env("VERISIM_CERT_SIGNER")

      assert {:error, :signer_unavailable} =
               VCLProofCertificate.generate_certificate(@obligation, @witness, CertKeys.binding())
    end
  end
end
