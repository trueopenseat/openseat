defmodule Hello.Repo.Migrations.CreateVisits do
  use Ecto.Migration

  def change do
    create table(:visits) do
      add :visitor, :string, null: false

      timestamps(type: :utc_datetime)
    end
  end
end
