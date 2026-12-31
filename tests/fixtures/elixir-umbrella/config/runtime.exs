import Config

if socket = System.get_env("OPENSEAT_SOCKET") do
  config :web, socket: socket
end
