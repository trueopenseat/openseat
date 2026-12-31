defmodule Hello.Visit do
  use Ecto.Schema

  import Ecto.Query, only: [where: 2]

  schema "visits" do
    field :visitor, :string

    timestamps(type: :utc_datetime)
  end

  @doc "Notes a visit, and returns how often this visitor was here."
  def record(visitor) do
    Hello.Repo.insert!(%__MODULE__{visitor: visitor})
    __MODULE__ |> where(visitor: ^visitor) |> Hello.Repo.aggregate(:count)
  end
end
