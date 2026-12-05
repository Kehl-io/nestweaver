//! Standalone, pinned pre-migration fixture writer. Never opens a user's DB.
use lbug::{Connection, Database, SystemConfig};
use std::path::Path;

fn config() -> SystemConfig {
    SystemConfig::default()
        .max_db_size(1 << 30)
        .max_num_threads(1)
        .buffer_pool_size(64 << 20)
        .auto_checkpoint(false)
        .throw_on_wal_replay_failure(true)
        .enable_multi_writes(false)
}
fn exec(c: &Connection<'_>, query: &str) {
    c.query(query).unwrap_or_else(|e| panic!("{query}: {e}"));
}
fn scalar(c: &Connection<'_>, query: &str) -> String {
    c.query(query)
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .flatten()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}
fn verify_version(c: &Connection<'_>) {
    let version = scalar(c, "CALL db_version() RETURN *");
    let storage = scalar(c, "CALL storage_version() RETURN *");
    assert!(version == "0.22.3", "unexpected engine version {version}");
    assert_eq!(storage, "49", "unexpected storage version");
}
fn populate(c: &Connection<'_>) {
    for q in include_str!("../schema.cypher")
        .lines()
        .filter(|q| !q.trim().is_empty())
    {
        exec(c, q);
    }
    for table in [
        "File",
        "Service",
        "Vault",
        "Note",
        "Heading",
        "Section",
        "Tag",
        "Project",
        "Contract",
        "UnresolvedWikilink",
        "RegexScopeState",
        "RegexScopeOutbox",
    ] {
        exec(c, &format!("CREATE (n:{table} {{uid: 'fixture:é'}})"));
    }
    for q in [
        "CREATE (:Repo {uid:'repo:default:café',url:'file:///fixture/café',indexed_sha:'local',staleness_commits_behind:0,instance_id:'default',name:'café',root_path:'fixture-repo'})",
        "CREATE (:Symbol {uid:'sym:default:café:grüßen',name:'grüßen',kind:'Function',repo_uid:'repo:default:café',file_path:'café.js',start_line:1,end_line:1})",
        "CREATE (:FixtureList {uid:'fixture:é',tags:['café','雪']})",
        "CREATE (:Meta {key:'storage.string_hash',value:'zero-extend-v1'})",
        "CREATE (:Meta {key:'publication.brain_uuid',value:'3f2b8c1e-5d4a-4e6f-9a7b-1c2d3e4f5a6b'})",
        "CREATE (:Meta {key:'publication.publication_uuid',value:'7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c0d'})",
        "CREATE (:Meta {key:'instance.data_instance_id',value:'default'})",
    ] { exec(c, q); }
    for ddl in include_str!("../schema.cypher")
        .lines()
        .filter(|q| q.starts_with("CREATE REL TABLE"))
    {
        let tail = ddl.split_once("IF NOT EXISTS ").unwrap().1;
        let (name, spec) = tail.split_once('(').unwrap();
        let spec = spec.trim_start().strip_prefix("FROM ").unwrap();
        let (from, spec) = spec.split_once(" TO ").unwrap();
        let to = spec.split([',', ')']).next().unwrap().trim();
        let key = |table: &str| match table {
            "Repo" => "repo:default:café",
            "Symbol" => "sym:default:café:grüßen",
            _ => "fixture:é",
        };
        exec(
            c,
            &format!(
                "MATCH (a:{from} {{uid:'{}'}}), (b:{to} {{uid:'{}'}}) CREATE (a)-[:{name}]->(b)",
                key(from.trim()),
                key(to)
            ),
        );
    }
}
fn verify_rows(c: &Connection<'_>, wal: bool) {
    assert_eq!(
        scalar(
            c,
            "MATCH (r:Repo {uid:'repo:default:café'}) RETURN count(r)"
        ),
        "1"
    );
    assert_eq!(
        scalar(
            c,
            "MATCH (s:Symbol {uid:'sym:default:café:grüßen'}) RETURN count(s)"
        ),
        "1"
    );
    assert!(scalar(c, "MATCH (n:FixtureList {uid:'fixture:é'}) RETURN n.tags").contains("雪"));
    for ddl in include_str!("../schema.cypher")
        .lines()
        .filter(|q| q.starts_with("CREATE REL TABLE"))
    {
        let name = ddl
            .split_once("IF NOT EXISTS ")
            .unwrap()
            .1
            .split('(')
            .next()
            .unwrap();
        assert_eq!(
            scalar(c, &format!("MATCH ()-[r:{name}]->() RETURN count(r)")),
            "1",
            "{name}"
        );
    }
    let expected = if wal { "1" } else { "0" };
    assert_eq!(
        scalar(
            c,
            "MATCH (r:Repo {uid:'repo:default:wal-雪'}) RETURN count(r)"
        ),
        expected
    );
}
fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mode: create, wal or verify");
    let path = args.next().expect("database path");
    assert!(!args.any(|_| true));
    if mode == "verify-refusal" {
        match Database::new(Path::new(&path), config()) {
            Ok(_) => panic!("strict replay unexpectedly accepted a torn WAL"),
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains("Reading past the end")
                        || message.to_lowercase().contains("wal"),
                    "unexpected error: {message}"
                );
                println!("strict WAL replay refused the torn file: {message}");
            }
        }
        return;
    }
    let db = Database::new(Path::new(&path), config()).unwrap();
    let c = Connection::new(&db).unwrap();
    verify_version(&c);
    match mode.as_str() {
        "create" => {
            populate(&c);
            exec(&c, "CHECKPOINT");
            verify_rows(&c, false);
        }
        "wal" => {
            exec(&c, "CALL force_checkpoint_on_close=false");
            exec(&c, "CREATE (:Repo {uid:'repo:default:wal-雪',url:'file:///fixture/wal',indexed_sha:'wal',instance_id:'default'})");
            verify_rows(&c, true);
        }
        "verify-clean" => verify_rows(&c, false),
        "verify-wal" => verify_rows(&c, true),
        _ => panic!("unknown mode"),
    }
}
