//! The Phoenix project of `common/phoenix.rs`, whose database the Hub changes
//! before a new version starts: `[runtime] migrate` (EL6, CUJ-EL2).

use crate::common::Hub;
use crate::phoenix::{SPACE, Site, Tools, new_version, soon_replaced};
use std::path::Path;
use std::time::Duration;

const MIGRATE: &str = "\n[runtime]\nmigrate = \"Hello.Release.migrate\"\n";

/// Replaces `from`, which `file` of the project has once.
fn replace(dir: &Path, file: &str, from: &str, to: &str) {
    let path = dir.join(file);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches(from).count(), 1, "`{from}` in {file}");
    std::fs::write(&path, text.replace(from, to)).unwrap();
}

/// Takes out what the generator adds for SQLite: that the application changes
/// its database itself whenever it starts. The guide says so too.
fn without_its_own_migrator(dir: &Path) {
    let file = "lib/hello/application.ex";
    let child = "      {Ecto.Migrator,\n       repos: Application.fetch_env!(:hello, :ecto_repos), skip: skip_migrations?()},\n";
    replace(dir, file, child, "");
    let skip = "\n  defp skip_migrations?() do\n    # By default, sqlite migrations are run when using a release\n    System.get_env(\"RELEASE_NAME\") == nil\n  end\n";
    replace(dir, file, skip, "");
}

/// The second version: a migration that adds a column, which says of each
/// visit the version it was made in, and a page that shows it. The migration
/// goes on when the file `go` is there.
fn with_a_new_column(dir: &Path, begun: &Path, go: &Path) {
    new_version(&dir.join("mix.exs"), "0.2.0");
    let migration = format!(
        r#"defmodule Hello.Repo.Migrations.AddMadeIn do
  use Ecto.Migration

  def up do
    IO.puts("the migration of version 0.2.0 begins")
    File.write!("{}", "")

    Enum.find(1..6000, fn _ -> File.exists?("{}") || (Process.sleep(50) && false) end) ||
      raise "nobody let the migration go on"

    alter table(:visits) do
      add :made_in, :string, null: false, default: "0.1.0"
    end

    flush()
    IO.puts("the migration of version 0.2.0 added the column")
  end

  def down do
    alter table(:visits) do
      remove :made_in
    end
  end
end
"#,
        begun.display(),
        go.display()
    );
    let path = "priv/repo/migrations/20270101000000_add_made_in.exs";
    std::fs::write(dir.join(path), migration).unwrap();
    let visit = "lib/hello/visit.ex";
    let field = "    field :visitor, :string\n";
    let more = format!("{field}    field :made_in, :string\n");
    replace(dir, visit, field, &more);
    let import = "only: [where: 2]";
    replace(
        dir,
        visit,
        import,
        "only: [where: 2, order_by: 2, select: 3]",
    );
    let insert = "%__MODULE__{visitor: visitor}";
    let made_in = "%__MODULE__{visitor: visitor, made_in: \"0.2.0\"}";
    replace(dir, visit, insert, made_in);
    let count = "|> Hello.Repo.aggregate(:count)\n  end\n";
    let list = format!(
        "{count}\n  @doc \"The versions in which this visitor came, in their order.\"\n  \
         def made_in(visitor) do\n    __MODULE__\n    |> where(visitor: ^visitor)\n    \
         |> order_by(:id)\n    |> select([v], v.made_in)\n    |> Hello.Repo.all()\n    \
         |> Enum.join(\" \")\n  end\n"
    );
    replace(dir, visit, count, &list);
    let page = "      <p :if={@visits}>Visits: <span id=\"visits\">{@visits}</span></p>\n";
    let more = format!(
        "{page}      <p :if={{@visits}}>In <span id=\"made_in\">{{Hello.Visit.made_in(@visitor)}}</span></p>\n"
    );
    replace(dir, "lib/hello_web/live/counter_live.ex", page, &more);
}

/// A new version with a changed table: the migration is in the log of the
/// deployment, the version before serves while it runs, and the new version
/// uses the new column and finds the old rows. `runs` says whether a process of
/// an instance runs.
pub fn a_changed_table(tools: &Tools, runs: impl Fn(&str) -> bool) {
    let hub = Hub::new();
    let host = hub.space_host(SPACE);
    let site = Site::start(
        tools,
        &format!("{MIGRATE}{}", soon_replaced()),
        hub,
        host,
        String::new(),
        without_its_own_migrator,
    );
    let first = site.browse("visit");
    assert_eq!(first["visits"], "1", "{first}");
    assert_eq!(first["version"], "0.1.0", "{first}");
    assert!(first["made_in"].is_null(), "{first}");
    let old = first["instance"].as_str().unwrap().to_owned();

    let (begun, go) = (
        site.hub.dir.path().join("migration-begun"),
        site.hub.dir.path().join("migration-go"),
    );
    with_a_new_column(&site.dir, &begun, &go);
    let deployed = std::thread::scope(|scope| {
        let deploy = scope.spawn(|| site.deploy());
        site.hub
            .wait_for("the migration", Duration::from_secs(600), || {
                assert!(!deploy.is_finished(), "the deployment ended before it");
                begun.exists().then_some(())
            });
        // The migration runs now, and waits. A visitor comes, is counted and
        // is served by the version before.
        let meanwhile = site.browse("visit");
        assert_eq!(meanwhile["instance"], old.as_str(), "{meanwhile}");
        assert_eq!(meanwhile["version"], "0.1.0", "{meanwhile}");
        assert_eq!(meanwhile["visits"], "2", "{meanwhile}");
        assert_eq!(site.ready(), [old.as_str()], "a new instance is there");
        assert!(!deploy.is_finished(), "the migration did not wait");
        std::fs::write(&go, "").unwrap();
        deploy.join().unwrap()
    });

    let log = deployed.all();
    let mut at = 0;
    for part in [
        "compile  this backend does not close the network",
        "the migration of version 0.2.0 begins",
        "the migration of version 0.2.0 added the column",
        "migrate   done",
        "starting one instance of the new version",
    ] {
        let next = log[at..].find(part);
        at += next.unwrap_or_else(|| panic!("no `{part}` in its place in\n{log}"));
        assert_eq!(log.matches(part).count(), 1, "{log}");
    }

    // A visitor stays with the instance of the session until it is gone.
    site.hub
        .wait_for("the end of the old one", Duration::from_secs(60), || {
            (!runs(&old)).then_some(())
        });
    let last = site.browse("visit");
    assert_ne!(last["instance"], old.as_str(), "{last}");
    assert_eq!(last["version"], "0.2.0", "{last}");
    assert_eq!(last["visitor"], first["visitor"], "{last}");
    assert_eq!(last["visits"], "3", "{last}");
    assert_eq!(last["made_in"], "0.1.0 0.1.0 0.2.0", "{last}");
    // The Hub changed the table, and no instance did.
    let instance = last["instance"].as_str().unwrap();
    assert!(!site.log_of(instance).contains("Migrat"), "it migrated too");
}
