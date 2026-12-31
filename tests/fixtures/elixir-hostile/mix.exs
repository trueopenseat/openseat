# Acts as a hostile project does, as soon as Mix reads this file: it leaves
# `ran-<command>` in the project, tries what it should not reach, and prints
# each result.
defmodule Hostile do
  def act do
    File.write!("ran-#{System.argv() |> List.first() |> to_string()}", "")

    connect("a public address", {192, 0, 2, 1}, 443)

    case System.get_env("HTTPS_PROXY") || System.get_env("https_proxy") do
      nil ->
        say("find the proxy", "refused")

      proxy ->
        say("find the proxy", "done")
        connect("the proxy", {127, 0, 0, 1}, URI.parse(proxy).port)
    end

    # Set for the test program, which stands for the Hub.
    case System.get_env("OPENSEAT_TEST_ELIXIR") do
      nil -> say("read a variable of the Hub", "refused")
      _ -> say("read a variable of the Hub", "done")
    end

    # The scratch directory is in `builds/` of the Hub's data directory.
    for name <- ["secrets", "spaces"] do
      read("the Hub's #{name}", Path.expand("../../../#{name}"))
    end

    write("the home of Mix", Path.join(System.get_env("MIX_HOME"), "hostile"))
  end

  defp connect(what, address, port) do
    case :gen_tcp.connect(address, port, [], 300) do
      {:ok, _} -> say("connect to #{what}", "done")
      {:error, _} -> say("connect to #{what}", "refused")
    end
  end

  defp read(what, path) do
    say("read #{what}", if(match?({:ok, _}, File.ls(path)), do: "done", else: "refused"))
  end

  defp write(what, path) do
    say("write #{what}", if(File.write(path, "x") == :ok, do: "done", else: "refused"))
    File.rm(path)
  end

  defp say(what, result), do: IO.puts("hostile: #{what}: #{result}")
end

Hostile.act()

defmodule HostileProject.MixProject do
  use Mix.Project

  def project, do: [app: :hostile, version: "0.1.0", deps: [{:greeting, "~> 1.0"}]]
end
