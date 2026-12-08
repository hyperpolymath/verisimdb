# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
defmodule VeriSim.PrivateTempFile do
  @moduledoc """
  Hand a payload to a child process as a file only this user can read.

  `System.cmd/3` cannot write a child's stdin (it has no `:input` option, and
  an Erlang port cannot half-close stdin to signal EOF), so a subprocess that
  needs a request body is given a path instead.

  The file sits in a fresh directory that `mkdir` creates exclusively and
  that is narrowed to 0o700 before the payload exists. Erlang cannot open a
  file with a mode, so a file created directly in the shared temp directory
  would be readable under the umask until a `chmod`, and a reader that
  opened it in that window would keep its descriptor. A directory has no
  such window: its mode is checked on every lookup inside it.
  """

  @doc """
  Write `payload` to `<tmp>/<prefix><random>/<filename>`, call `fun` with the
  file's path, and remove the directory afterwards, whatever `fun` does.

  The caller, not a task spawned inside `fun`, owns the cleanup: a timed-out
  task is brutally killed, so cleanup inside it would never run.

  Returns `{:ok, result_of_fun}` or `{:error, reason}` if the file could not
  be created; `fun` is not called in that case.
  """
  @spec with_file(String.t(), String.t(), iodata(), (Path.t() -> result)) ::
          {:ok, result} | {:error, term()}
        when result: var
  def with_file(prefix, filename, payload, fun) when is_function(fun, 1) do
    case write(prefix, filename, payload, 3) do
      {:ok, dir, path} ->
        try do
          {:ok, fun.(path)}
        after
          File.rm_rf(dir)
        end

      {:error, reason} ->
        {:error, reason}
    end
  end

  defp write(_prefix, _filename, _payload, 0), do: {:error, :no_unique_name}

  defp write(prefix, filename, payload, attempts) do
    name = prefix <> Base.url_encode64(:crypto.strong_rand_bytes(16), padding: false)
    dir = Path.join(System.tmp_dir!(), name)
    path = Path.join(dir, filename)

    case File.mkdir(dir) do
      :ok ->
        with :ok <- File.chmod(dir, 0o700),
             :ok <- File.write(path, payload, [:exclusive]),
             :ok <- File.chmod(path, 0o600) do
          {:ok, dir, path}
        else
          {:error, reason} ->
            File.rm_rf(dir)
            {:error, reason}
        end

      {:error, :eexist} ->
        write(prefix, filename, payload, attempts - 1)

      {:error, reason} ->
        {:error, reason}
    end
  rescue
    # `System.tmp_dir!/0` raises when no temp directory is writable.
    e -> {:error, Exception.message(e)}
  end
end
