//! Pins SQLite's SQL as it was when the Postgres store was written beside
//! it (stage 5): the SHA-256 of every migration in `migrations/sqlite`, and
//! of the SQL texts of every file of `src/sqlite`. A change to SQLite's SQL
//! fails here, so that it is made on purpose and in both stores.
//!
//! After a deliberate change, run this test, check that the change is the
//! one intended, and copy the printed table into `PINS`.

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::Path;

/// File, number of SQL texts (0 for a migration), and SHA-256.
const PINS: &[(&str, usize, &str)] = &[
    (
        "migrations/sqlite/0001_initial.sql",
        0,
        "ea54e0b75167e3b8aaf15abe45e4464b4b7867ab7a2ca27c7d809d350809b7f1",
    ),
    (
        "migrations/sqlite/0002_stage_2a.sql",
        0,
        "94472246caa413bfc7ed4e11be3cc9cd383d15363609536ad478b463a064b31e",
    ),
    (
        "migrations/sqlite/0003_jobs.sql",
        0,
        "65895f4c388e69f9d38b57b3bfe2858e7c81920bc296a89d4604dac9f691a27e",
    ),
    (
        "migrations/sqlite/0004_addresses.sql",
        0,
        "8f3f99361703a3320d7c4acd2bbb90d172bad94beeb18bfbbbbd20a23656ed50",
    ),
    (
        "migrations/sqlite/0005_device_prefix.sql",
        0,
        "9028a08261f315a0a6b63cef93b9548e8c9ecc1f97e6b49f2d0056b67258ec50",
    ),
    (
        "migrations/sqlite/0006_custom_domains.sql",
        0,
        "68ec36f9be5d5df887443abde5157e7c98a8001c84a3667e3216ac26e61e600f",
    ),
    (
        "migrations/sqlite/0007_integrations.sql",
        0,
        "f66148e5a0b78701cc84e752152320347ca2d1c60ea58efa93cdf85c27b8d8c3",
    ),
    (
        "migrations/sqlite/0008_hub_socket.sql",
        0,
        "5b40427a1fae64ad27623e67a0ffae443dcc4fed7f261f81c5083dbf894a5d84",
    ),
    (
        "migrations/sqlite/0009_scheduler.sql",
        0,
        "ccaeac7d28296b85a74d6fc7bcaee76895d24a1c01be6568fbb5386ddc108505",
    ),
    (
        "migrations/sqlite/0010_mail.sql",
        0,
        "0587a7779b7bfa8d2aac6b8a7e7090036e82ab3b39b7ed261b4f8dcc7da82452",
    ),
    (
        "migrations/sqlite/0011_follow.sql",
        0,
        "7d557270c661384a3aaadf14ab90185e788a05a1182437a2018929bbc3b2f1eb",
    ),
    (
        "migrations/sqlite/0012_foreign_bundles.sql",
        0,
        "14792f10b1d3316337e752f638c1991accadd3cdc6ae195e3ee7b21a54d22fde",
    ),
    (
        "migrations/sqlite/0013_connect_tokens.sql",
        0,
        "1a4a8925d0dfcf4ae3b20213923d57acd7db133c82ad89c2084a9e62c7f51d00",
    ),
    (
        "migrations/sqlite/0014_saml.sql",
        0,
        "06359d89366f806c69743a5e182f94311292f60778c9b4a6a8cb4b3da1b2d1c3",
    ),
    (
        "migrations/sqlite/0015_params.sql",
        0,
        "0d0621c2c0b7ffdee4a059041b44f9f6934f92cb052a71048915f349e9d46a43",
    ),
    (
        "migrations/sqlite/0016_variants.sql",
        0,
        "587e00b29dd73850c822c7e85e43910143a2555385b65876e3bb9c1aaefbfe5b",
    ),
    (
        "migrations/sqlite/0017_backends.sql",
        0,
        "fe6e91c6325b0dac26b90142e337f4d8d548e4308b8d372b2fceed23af3b825f",
    ),
    (
        "migrations/sqlite/0018_podman.sql",
        0,
        "025e9001a99c499cf768accfd725cbaedf1008d6e030b9ce39724909a18c41a2",
    ),
    (
        "migrations/sqlite/0019_remains.sql",
        0,
        "6eeeacfc7834ffcfbf75383ea7fddf97ba551e086500dcfc47c1f629b6864529",
    ),
    (
        "migrations/sqlite/0020_installation.sql",
        0,
        "5f5e10194f71aaa631bf91ce1115649848bc8f703344864101a6b3098146ba42",
    ),
    (
        "migrations/sqlite/0021_members.sql",
        0,
        "22f4d3a81a6588db0c809d42eb642035098279e4348a13a57da405d994155cca",
    ),
    (
        "migrations/sqlite/0022_run_holder.sql",
        0,
        "9f9a087323ffbaf9838a208a5ab23505ef5faed75aebe2ca910027a968557a54",
    ),
    (
        "migrations/sqlite/0023_placement.sql",
        0,
        "b5be25ea886dd420343a6538216b4d4b1bc658d62547efbca1b868102ef01fd3",
    ),
    (
        "migrations/sqlite/0024_claims.sql",
        0,
        "288e2420dd4f1c555ba9555de99fbed5c403270c5c121877b0118b16a75a8286",
    ),
    (
        "migrations/sqlite/0025_bound_count.sql",
        0,
        "0c436954c75269b79b4af8a72dc3d53268154781650a7dd65b021480df95f6a5",
    ),
    (
        "migrations/sqlite/0026_dashboard_token.sql",
        0,
        "919ff142c5eda82dcaac68988364e5bb0f9536f6921de7c0eed2d7beaee14283",
    ),
    (
        "migrations/sqlite/0027_reviews.sql",
        0,
        "bc3a1a9ade0a610c69762c5d68b6164be0e91230f74dac878de44fd813518353",
    ),
    (
        "migrations/sqlite/0028_review_proofs.sql",
        0,
        "aabb6a2fc12d17ccd4e3e0145d82b7489d6a6b1e0252046436b7dcaabc507773",
    ),
    (
        "migrations/sqlite/0029_change_note.sql",
        0,
        "e705e0d7323644e385ca280a8dc2caf5e579cb64e4ca219c025c04c0b700418a",
    ),
    (
        "migrations/sqlite/0030_confirm.sql",
        0,
        "970f37a21bbc9d1c75b19bf9e66bf1612864f4249eced7f61198d2d8a6b06eae",
    ),
    (
        "migrations/sqlite/0031_hooks.sql",
        0,
        "e228c6f04af3b9464948b7a8699c773092db1667e819f39ea635bac5eb0aea9c",
    ),
    (
        "migrations/sqlite/0032_deployment_told.sql",
        0,
        "c274021b8bff3a81c0d74ae912f9c5aa2d3a0e0639d05806b82f906281d950ce",
    ),
    (
        "migrations/sqlite/0033_drained.sql",
        0,
        "0fab60b1a4425ae1d2bd1347bed28dffe73e48539d594c3758b8d4f2370a377d",
    ),
    (
        "migrations/sqlite/0034_release.sql",
        0,
        "45f87d9953e7b83d4bc870ce14b9684d9b846043a6656ac5b58b63ba25df614e",
    ),
    (
        "migrations/sqlite/0035_remote_instances.sql",
        0,
        "8fc598fe4173692d631c45eb8a9cbe3e2af17fff42a980d8c0b3e8455d647555",
    ),
    (
        "migrations/sqlite/0036_remote_sweeps.sql",
        0,
        "afa6c5bfd5cb38d942ddf8d34ed47e09fbde7632cc48a8c19a9ee49b9218c865",
    ),
    (
        "migrations/sqlite/0037_remote_capacity.sql",
        0,
        "c781dec79dff95f0b10f4a8c14a55a3293075cfa31c5eec33869e85dc4ebef60",
    ),
    (
        "migrations/sqlite/0038_hub_lock.sql",
        0,
        "0f8026591ab1665c1201418f1fdbe30f18ae5891ff42872762966fc8a806ed6b",
    ),
    (
        "migrations/sqlite/0039_roles.sql",
        0,
        "d8af8ccd41ba315bfc3155ba23fb5e33770acaccc66d608e9106af5445eb6ce3",
    ),
    (
        "migrations/sqlite/0040_galaxies.sql",
        0,
        "395f61d300400b9eef6b9335fe1b6cbad72a0481c3a88e4587675f04eee9d816",
    ),
    (
        "migrations/sqlite/0041_volume_former_users.sql",
        0,
        "e910ac77bfcf3f070ed2c8fa3e111148b884824e824c95a5040b00b07101da1a",
    ),
    (
        "migrations/sqlite/0042_generated_values.sql",
        0,
        "a17f86e509e84094a79c0d29025ec84f063d2b37ccd8bc76c8eb253239329c0d",
    ),
    (
        "migrations/sqlite/0043_cargo_caches.sql",
        0,
        "a1eedb437fa439f1992354812bcc7ffa712d187310746c0520a7903f8b8ced1d",
    ),
    (
        "src/sqlite/accounts.rs",
        66,
        "f431c017be4927ddd5a9ded36d10f540152a0baa8987dfc97ae32d74987ede2d",
    ),
    (
        "src/sqlite/addresses.rs",
        17,
        "ff021f9a0e562585e3d855b99e5c20b571372cce81f1f13b333ff195a182374a",
    ),
    (
        "src/sqlite/backends.rs",
        32,
        "698924ec2b970b1ef0f2aed2cf802be35d4c23ea54197a79dab91c432a091433",
    ),
    (
        "src/sqlite/cargo_caches.rs",
        3,
        "1f4dfdb4c3f66eab88e3da3b9f304a585c55bea750d17809192b129c1e2a1589",
    ),
    (
        "src/sqlite/copy.rs",
        14,
        "e20d5f738ca8a8f03127f3ae4c9957dba10050d056f732a5e1789a917310384b",
    ),
    (
        "src/sqlite/dashboard.rs",
        11,
        "054bfbb58fd2a8f6d1bc88b331aa175ef0f758d432096e8777cfda6d1d3b72ec",
    ),
    (
        "src/sqlite/deploys.rs",
        42,
        "d116a616771f3b674f82e46216447a8b4bfff691991e3ce8ee36e6c46b3fea64",
    ),
    (
        "src/sqlite/environments.rs",
        31,
        "1072501357fd5f0a08e8bb9f791d8afe2646648ab0c811b0c3ede4789ac8c73a",
    ),
    (
        "src/sqlite/events.rs",
        8,
        "ed3520bacdc7f1cf82f7f69a36b64340c664a55d3a58e45bc5784d515799a89e",
    ),
    (
        "src/sqlite/foreign.rs",
        9,
        "3833468a79769636da187a14c058abb46cdfc1694fd480a3a27432583dbfd8af",
    ),
    (
        "src/sqlite/galaxies.rs",
        48,
        "da983ed261b2706b3c82ebc891db7d15a2bc7b5b656728682987df777c955583",
    ),
    (
        "src/sqlite/generated.rs",
        5,
        "39308522ccf0a092fee4f1cbe36b18d52878d9c63b235a6f7d8b7456bad9d28a",
    ),
    (
        "src/sqlite/hooks.rs",
        21,
        "fc199350ede6d373c1e62b7ff38c5c96e1f3d67385d96ee9f43221805c9d871d",
    ),
    (
        "src/sqlite/host_accounts.rs",
        3,
        "7584c1a46d368c9c598a1b3a7d8828a78af65f0d41f50f40f3b2acf87e3f1188",
    ),
    (
        "src/sqlite/hub_socket.rs",
        27,
        "9ef6da020fd10b43fec0fde360350f5d08cdf0507481c86ad033905e7fde63f8",
    ),
    (
        "src/sqlite/images.rs",
        8,
        "2a37aa34293d98861ba54455995c8fd5546e4cd512b7683ae148b32af92dac63",
    ),
    (
        "src/sqlite/installation.rs",
        7,
        "c77d0f8fd8ce11761ac6e8f1638f32198abb86bdba623ae9671186220ab8ecc8",
    ),
    (
        "src/sqlite/integrations.rs",
        50,
        "5b3048a180453c04479665fec9bf0f46c0d0f2537f58d6123df2c624672dd7be",
    ),
    (
        "src/sqlite/leases.rs",
        2,
        "3c4c3778751508222de84e068fea222e0e93d8fe05bd11912a4875799ef07e0c",
    ),
    (
        "src/sqlite/mail.rs",
        23,
        "1f7590c80d09f5ff86addbbcf84f958a25fef8004e63a4b86afeebe3c15897e7",
    ),
    (
        "src/sqlite/members.rs",
        56,
        "2ba8340d2bd3a298dfecee421d6b7db458703db8a84f30ae6cb5aa902d5a6b63",
    ),
    (
        "src/sqlite/mod.rs",
        31,
        "d6f16abeeedf1cc3ab4bc39805fe6d4fb8e62353b63fe796700bd72943ca4c97",
    ),
    (
        "src/sqlite/notify.rs",
        34,
        "9f35f43bccdfec161fb8fd20af8f8c6284c313a11380560abff3dd4a37ee947a",
    ),
    (
        "src/sqlite/placement.rs",
        51,
        "0eac7745ffe7c3e880bee2b88ef4f4d8ea9878e58da6246be6719148b284a54f",
    ),
    (
        "src/sqlite/providers.rs",
        29,
        "f76fd604ad83563b422710fa6a69e883ba76cb37e42bffc0838c2174f018c803",
    ),
    (
        "src/sqlite/rebuilds.rs",
        14,
        "6ffb25df7355577e59831b9fd9b069290046522ce9eb757045b62b7dd646b8e0",
    ),
    (
        "src/sqlite/remains.rs",
        13,
        "92bd483355888df33d91e7089136c10ae1300a62f5536e216845681e779f01cd",
    ),
    (
        "src/sqlite/remote.rs",
        26,
        "a3e0c9ce71904115152eceffdca29a8daa749b15af13d8879bcdba98abfad337",
    ),
    (
        "src/sqlite/reviews.rs",
        10,
        "9825cb29c3f635c116d3daff1c6cb250381d9b580b423457e3f8391ba878af99",
    ),
    (
        "src/sqlite/roles.rs",
        40,
        "5ceb0686cc7969164d2d7ff93b0b862cbf3bb41d285e0b0152d75453e6a172e5",
    ),
    (
        "src/sqlite/runs.rs",
        53,
        "e8d4111cd796002ea5f552f4fa262939d2c73ecdd0b61075f12e665fc7f8807f",
    ),
    (
        "src/sqlite/safeguards.rs",
        7,
        "19ea649fa60ed11ae8e2ec6ebbbf7a92d93af597b0ba23c79d06c9074ddee12b",
    ),
    (
        "src/sqlite/saml.rs",
        13,
        "665b7774bc36c47a7a0f9692f67cad5e435c506f74d1f34f2fedc5935df85e8d",
    ),
    (
        "src/sqlite/schedules.rs",
        14,
        "9179392e372bd9585eb4fd90b4f7b13817b58f0d7003cc9763c6d839f827cb5d",
    ),
    (
        "src/sqlite/schema.rs",
        12,
        "cc9baf618a54561314f23ea8427a95f920b545c7a4536159967fc6e6b107c00d",
    ),
    (
        "src/sqlite/sessions.rs",
        21,
        "985f9bf7691549eefab5cea2fd7860fa8269007ed2114bbf779cde69910a698f",
    ),
    (
        "src/sqlite/spaces.rs",
        101,
        "cb8e304c47b763220e36b263f57f49b2c84261eacd251637a8c9a70d771cef20",
    ),
    (
        "src/sqlite/variants.rs",
        23,
        "431133837a07f0dbedb1336b5c59e190b1eb40cc9b536a985f596a229cb10b2c",
    ),
    (
        "src/sqlite/volumes.rs",
        23,
        "7ac81900b6dab1e911b62fa8adce4495b2dd0eca8a41c944aad3fcc012cf2d51",
    ),
];

/// The words that make a text of the source SQL.
const SQL_WORDS: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "PRAGMA", "BEGIN", "COMMIT",
    "ROLLBACK", "REPLACE", "VACUUM", "WITH",
];

/// The string literals of a Rust source, in order, as written between their
/// quotes. Comments and character literals are skipped.
fn literals(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'\'' => {
                // A character literal, or a lifetime.
                if bytes.get(i + 1) == Some(&b'\\') {
                    i += 2;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    i += 1;
                } else if bytes.get(i + 2) == Some(&b'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b'r' if matches!(bytes.get(i + 1), Some(b'"' | b'#'))
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')) =>
            {
                let mut j = i + 1;
                let mut hashes = 0;
                while bytes.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if bytes.get(j) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let start = j + 1;
                let close = format!("\"{}", "#".repeat(hashes));
                let end = start + source[start..].find(&close).expect("a closed raw text");
                found.push(source[start..end].to_owned());
                i = end + close.len();
            }
            b'"' => {
                let start = i + 1;
                let mut j = start;
                while bytes[j] != b'"' {
                    j += if bytes[j] == b'\\' { 2 } else { 1 };
                }
                found.push(source[start..j].to_owned());
                i = j + 1;
            }
            _ => i += 1,
        }
    }
    found
}

/// Whether a text names one of the SQL words as a whole word.
fn is_sql(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| SQL_WORDS.contains(&word))
}

fn hex(digest: &[u8]) -> String {
    digest.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Every pinned file, with its count of SQL texts and its hash, in order.
fn measured(root: &Path) -> Vec<(String, usize, String)> {
    let mut rows = Vec::new();
    for (dir, extension) in [("migrations/sqlite", "sql"), ("src/sqlite", "rs")] {
        let mut files: Vec<_> = std::fs::read_dir(root.join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == extension))
            .collect();
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let name = format!("{dir}/{}", file.file_name().unwrap().to_string_lossy());
            if extension == "sql" {
                rows.push((name, 0, hex(&Sha256::digest(text.as_bytes()))));
                continue;
            }
            let mut hasher = Sha256::new();
            let mut count = 0;
            for literal in literals(&text).iter().filter(|l| is_sql(l)) {
                // Each text with its length, so that two cannot run together.
                hasher.update((literal.len() as u64).to_be_bytes());
                hasher.update(literal.as_bytes());
                count += 1;
            }
            rows.push((name, count, hex(&hasher.finalize())));
        }
    }
    rows
}

#[test]
fn literals_are_read_as_written() {
    let source = r##"
        // "not this"
        const A: &str = "SELECT a FROM t WHERE b = \"x\"";
        /* "nor this" */
        let c = '"';
        fn f<'a>(x: &'a str) {}
        const B: &str = r#"DELETE FROM "t""#;
    "##;
    let found = literals(source);
    assert_eq!(
        found,
        [r#"SELECT a FROM t WHERE b = \"x\""#, r#"DELETE FROM "t""#]
    );
    assert!(is_sql(&found[0]) && !is_sql("selected"));
}

#[test]
fn sqlite_sql_is_as_pinned() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let now = measured(root);
    let pinned: Vec<(String, usize, String)> = PINS
        .iter()
        .map(|(f, n, h)| ((*f).to_owned(), *n, (*h).to_owned()))
        .collect();
    if now != pinned {
        let mut table = String::new();
        for (file, count, hash) in &now {
            let _ = writeln!(table, "    (\"{file}\", {count}, \"{hash}\"),");
        }
        let changed: Vec<&str> = now
            .iter()
            .filter(|row| !pinned.contains(row))
            .map(|(f, _, _)| f.as_str())
            .chain(
                pinned
                    .iter()
                    .filter(|(f, _, _)| !now.iter().any(|(g, _, _)| g == f))
                    .map(|(f, _, _)| f.as_str()),
            )
            .collect();
        panic!(
            "SQLite's SQL changed in {changed:?}. If that is intended, make the same change \
             in the Postgres store and pin the new table:\n{table}"
        );
    }
}
