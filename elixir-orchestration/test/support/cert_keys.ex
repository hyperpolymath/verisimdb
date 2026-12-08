# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Test.CertKeys do
  @moduledoc """
  Throwaway Ed25519 certifier keys for tests.

  Every key here is generated when asked for and lives only in the test
  process. Nothing is read from or written to the repository.
  """

  @doc """
  A fresh certifier: `%{public: key, opts: opts}` where `opts` carries an
  in-process `:signer` and the matching `:public_key`, ready to pass to
  `VCLProofCertificate.generate_certificate/4` and `verify_certificate/2`.
  """
  def certifier do
    {public, secret} = :crypto.generate_key(:eddsa, :ed25519)

    signer = fn message ->
      {:ok, :crypto.sign(:eddsa, :none, message, [secret, :ed25519])}
    end

    %{public: public, secret: secret, opts: [signer: signer, public_key: public]}
  end

  @doc "A complete binding for `entity_id`, certified at `level`."
  def binding(entity_id \\ "entity-001", level \\ 6) do
    %{
      statement: "SELECT * FROM HEXAD '#{entity_id}' PROOF EXISTENCE(#{entity_id})",
      schema: %{},
      level: level,
      entity_id: entity_id
    }
  end
end
