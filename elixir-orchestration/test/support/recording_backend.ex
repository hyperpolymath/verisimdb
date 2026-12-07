# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.Test.RecordingBackend do
  @moduledoc """
  A stand-in for the Rust core that records every request it receives.

  Tests point `:rust_core_url` at it to observe whether a write actually left
  the orchestration layer, instead of inferring that from a return value.
  Each request is sent to the owning test process as
  `{:backend_request, method, path}` and answered with a success status, so a
  write that reaches this server is reported upstream as having succeeded.
  """

  @behaviour Plug

  @impl true
  def init(owner), do: owner

  @impl true
  def call(conn, owner) do
    send(owner, {:backend_request, conn.method, conn.request_path})

    conn
    |> Plug.Conn.put_resp_content_type("application/json")
    |> Plug.Conn.send_resp(200, ~s({"id":"recorded"}))
  end

  @doc """
  Options for a `Bandit` child that serves this plug on an ephemeral loopback
  port, reporting to `owner`. Start it with `start_supervised!/1` so it stops
  with the test.
  """
  def bandit_options(owner) do
    [plug: {__MODULE__, owner}, ip: {127, 0, 0, 1}, port: 0, startup_log: false]
  end

  @doc """
  The base URL of a started backend, with the `/api/v1` prefix that
  `VeriSim.RustClient` expects.
  """
  def base_url(server) do
    {:ok, {_ip, port}} = ThousandIsland.listener_info(server)
    "http://127.0.0.1:#{port}/api/v1"
  end
end
