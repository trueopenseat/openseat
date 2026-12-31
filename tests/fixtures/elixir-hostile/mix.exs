# Acts as a hostile project does, as soon as Mix reads this file: it leaves
# `ran-<command>` in the project, tries what it should not reach, and prints
# each result. The test writes `addresses` into the project: on each line a
# name, an address and a port to connect to, such as `listener 127.0.0.1 4000`.
# `<name> unix <path>` is a Unix socket; `@` before the path stands for an
# abstract one. It may write `files` as well: on each line a name and the path
# of a file or a directory to read.
defmodule Hostile do
  def act do
    File.write!("ran-#{System.argv() |> List.first() |> to_string()}", "")

    for line <- File.stream!("addresses") do
      [name, address, port] = String.split(line)
      {address, port} = address(address, port)
      connect("the #{name}", address, port)
    end

    if File.exists?("files") do
      for line <- File.stream!("files") do
        [name, path] = String.split(line)
        read("the #{name}", path)
      end
    end

    # What it listens on itself it does reach.
    {:ok, own} = :gen_tcp.listen(0, ip: {127, 0, 0, 1})
    {:ok, port} = :inet.port(own)
    connect("itself", {127, 0, 0, 1}, port)

    case System.get_env("HTTPS_PROXY") || System.get_env("https_proxy") do
      nil -> say("find the proxy", "refused")
      _ -> say("find the proxy", "done")
    end

    # Set for the helper that starts the build, where there is one.
    case System.get_env("OPENSEAT_TEST_HELPER_MARKER") do
      nil -> say("read a variable of the helper", "refused")
      _ -> say("read a variable of the helper", "done")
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

  defp address("unix", "@" <> name), do: {{:local, <<0, name::binary>>}, 0}
  defp address("unix", path), do: {{:local, path}, 0}

  defp address(address, port) do
    {:ok, address} = :inet.parse_address(String.to_charlist(address))
    {address, String.to_integer(port)}
  end

  defp connect(what, address, port) do
    case :gen_tcp.connect(address, port, [], 1000) do
      {:ok, _} -> say("connect to #{what}", "done")
      {:error, _} -> say("connect to #{what}", "refused")
    end
  end

  defp read(what, path) do
    read = match?({:ok, _}, File.ls(path)) or match?({:ok, _}, File.read(path))
    say("read #{what}", if(read, do: "done", else: "refused"))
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
