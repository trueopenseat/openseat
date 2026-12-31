defmodule Web.Application do
  use Application

  def start(_type, _arguments) do
    children =
      case Application.fetch_env(:web, :socket) do
        {:ok, socket} -> [{TinyHttp, socket: socket, handler: &answer/1}]
        :error -> []
      end

    Supervisor.start_link(children, strategy: :one_for_one, name: Web.Supervisor)
  end

  def answer("/"), do: {"200 OK", Core.words()}

  def answer("/static/" <> name) do
    {"200 OK", File.read!(Application.app_dir(:web, "priv/static/#{Path.basename(name)}"))}
  end
end
