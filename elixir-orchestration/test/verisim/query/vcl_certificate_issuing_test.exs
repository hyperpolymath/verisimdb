# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Query.VCLCertificateIssuingTest do
  @moduledoc """
  Certificate issuing through the executor, end to end.

  A proof query entering as text through `VCLExecutor.execute_string/2` gets
  signed certificates only when a gate certified a level for it. The
  certificates are bound to that statement, level and entity.
  """

  # Mutates the process-global environment and application config.
  use ExUnit.Case, async: false

  alias VeriSim.Query.{VCLBridge, VCLExecutor, VCLProofCertificate}
  alias VeriSim.Test.RecordingBackend

  @reference_signer Path.expand("../../../../scripts/cert-signer-openssl.sh", __DIR__)
  @statement "SELECT GRAPH.* FROM HEXAD entity-001 PROOF EXISTENCE(entity-001)"

  setup %{tmp_dir: tmp} do
    case VCLBridge.start_link([]) do
      {:ok, _pid} -> :ok
      {:error, {:already_started, _pid}} -> :ok
    end

    server = start_supervised!({Bandit, RecordingBackend.bandit_options(self())})
    previous_url = Application.get_env(:verisim, :rust_core_url)
    Application.put_env(:verisim, :rust_core_url, RecordingBackend.base_url(server))

    key_file = Path.join(tmp, "certifier.pem")
    der_file = Path.join(tmp, "certifier.pub.der")
    {_, 0} = System.cmd("openssl", ["genpkey", "-algorithm", "ed25519", "-out", key_file])

    {_, 0} =
      System.cmd("openssl", ~w(pkey -in #{key_file} -pubout -outform DER -out #{der_file}))

    der = File.read!(der_file)
    System.put_env("VERISIM_CERT_SIGNER", @reference_signer)
    System.put_env("VERISIM_CERT_SIGNER_KEY_FILE", key_file)

    System.put_env(
      "VERISIM_CERT_PUBLIC_KEY",
      Base.encode64(binary_part(der, byte_size(der) - 32, 32))
    )

    on_exit(fn ->
      Application.put_env(:verisim, :rust_core_url, previous_url)

      for name <-
            ~w(VERISIM_VCLT_GATE VERISIM_CERT_SIGNER VERISIM_CERT_SIGNER_KEY_FILE VERISIM_CERT_PUBLIC_KEY) do
        System.delete_env(name)
      end
    end)

    :ok
  end

  defp install_gate(tmp, level) do
    stub = Path.join(tmp, "gate-admit-#{level}")
    File.write!(stub, "#!/bin/sh\necho '{\"certified_level\":#{level},\"levels\":[]}'\nexit 0\n")
    File.chmod!(stub, 0o755)
    System.put_env("VERISIM_VCLT_GATE", stub)
  end

  @tag :tmp_dir
  test "with a gate verdict, certificates are issued and bound", %{tmp_dir: tmp} do
    install_gate(tmp, 6)

    assert {:ok, %{proof_certificate: proof}} = VCLExecutor.execute_string(@statement)
    assert proof.certificate_status == :issued
    assert [cert | _] = proof.verifiable_certificates

    assert :ok =
             VCLProofCertificate.verify_certificate(cert,
               expect: %{statement: @statement, schema: %{}, level: 6, entity_id: "entity-001"}
             )

    assert {:error, {:binding_mismatch, :level}} =
             VCLProofCertificate.verify_certificate(cert, expect: %{level: 10})
  end

  @tag :tmp_dir
  test "with no gate configured, no certificate is issued" do
    System.delete_env("VERISIM_VCLT_GATE")

    assert {:ok, %{proof_certificate: proof}} = VCLExecutor.execute_string(@statement)
    assert proof.verifiable_certificates == []
    assert proof.certificate_status == {:withheld, :level_not_certified}
  end

  @tag :tmp_dir
  test "a parsed AST executed without its statement gets no certificate", %{tmp_dir: tmp} do
    # A gate is configured, but `execute/2` was never given the text, so no
    # level was certified for this execution.
    install_gate(tmp, 6)
    {:ok, ast} = VCLBridge.parse(@statement)

    assert {:ok, %{proof_certificate: proof}} = VCLExecutor.execute(ast)
    assert proof.verifiable_certificates == []
    assert proof.certificate_status == {:withheld, :level_not_certified}
  end

  @tag :tmp_dir
  test "with a gate but no signer, no certificate is issued", %{tmp_dir: tmp} do
    install_gate(tmp, 6)
    System.delete_env("VERISIM_CERT_SIGNER")

    assert {:ok, %{proof_certificate: proof}} = VCLExecutor.execute_string(@statement)
    assert proof.verifiable_certificates == []
    assert proof.certificate_status == {:withheld, :signer_unavailable}
  end
end
