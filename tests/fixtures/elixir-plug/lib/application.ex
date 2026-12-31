defmodule Hello.Application do
  use Application

  def start(_type, _arguments) do
    children =
      case Application.fetch_env(:hello, :socket) do
        {:ok, socket} -> [{TinyHttp, socket: socket, handler: &Hello.answer/1}]
        :error -> []
      end

    Supervisor.start_link(children, strategy: :one_for_one, name: Hello.Supervisor)
  end

  # Called when the application was stopped in order, and not when its
  # process was killed.
  def stop(_state), do: IO.puts("hello: stopped in order")
end
