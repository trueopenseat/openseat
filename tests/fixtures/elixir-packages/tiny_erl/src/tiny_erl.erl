-module(tiny_erl).
-export([otp/0]).

otp() -> list_to_binary(erlang:system_info(otp_release)).
