defmodule TinyHttp do
  @moduledoc "Answers GET requests on a Unix socket, one for each connection."

  def child_spec(options) do
    %{id: __MODULE__, start: {__MODULE__, :start_link, [options]}, type: :worker}
  end

  def start_link(options) do
    socket = Keyword.fetch!(options, :socket)
    handler = Keyword.fetch!(options, :handler)
    options = [:binary, ip: {:local, socket}, packet: :http_bin, active: false]
    # The supervisor holds the listening socket.
    {:ok, listener} = :gen_tcp.listen(0, options)
    Task.start_link(fn -> accept(listener, handler) end)
  end

  defp accept(listener, handler) do
    {:ok, client} = :gen_tcp.accept(listener)
    {:ok, server} = Task.start(fn -> receive do: (:yours -> serve(client, handler)) end)
    :ok = :gen_tcp.controlling_process(client, server)
    send(server, :yours)
    accept(listener, handler)
  end

  defp serve(client, handler) do
    {:ok, {:http_request, _method, {:abs_path, path}, _version}} = :gen_tcp.recv(client, 0)
    skip_headers(client)
    {status, body} = handler.(path)

    :gen_tcp.send(client, [
      "HTTP/1.1 #{status}\r\ncontent-length: #{byte_size(body)}\r\n",
      "connection: close\r\n\r\n",
      body
    ])

    :gen_tcp.close(client)
  end

  defp skip_headers(client) do
    case :gen_tcp.recv(client, 0) do
      {:ok, :http_eoh} -> :ok
      {:ok, {:http_header, _, _, _, _}} -> skip_headers(client)
    end
  end
end
