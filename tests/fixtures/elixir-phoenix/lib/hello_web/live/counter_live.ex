defmodule HelloWeb.CounterLive do
  use HelloWeb, :live_view

  @impl true
  def mount(_params, %{"visitor" => visitor}, socket) do
    # Mounted twice: for the page, and again when LiveView connects.
    visits = if connected?(socket), do: Hello.Visit.record(visitor)

    {:ok,
     assign(socket,
       count: 0,
       visitor: visitor,
       visits: visits,
       instance: System.get_env("OPENSEAT_INSTANCE"),
       version: Application.spec(:hello, :vsn)
     )}
  end

  @impl true
  def handle_event("up", _params, socket) do
    {:noreply, update(socket, :count, &(&1 + 1))}
  end

  @impl true
  def render(assigns) do
    ~H"""
    <Layouts.app flash={@flash}>
      <p>Count: <span id="count">{@count}</span></p>
      <.button id="up" phx-click="up">
        <.icon name="hero-plus" /> One more
      </.button>
      <p>Visitor <span id="visitor">{@visitor}</span></p>
      <p :if={@visits}>Visits: <span id="visits">{@visits}</span></p>
      <p>Version <span id="version">{@version}</span> in <span id="instance">{@instance}</span></p>
    </Layouts.app>
    """
  end
end
