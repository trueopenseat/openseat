use openseat_content::*;
fn reg(text: &str) -> Result<Registry, openseat_types::Error> {
    Registry::load(&[DefinitionSource::new("t.star", text)], Limits::default())
}
const HEAD: &str = "content_type(name='t', api_version=1, definition_version='1', kind='service', slot_unit='request')\n";
fn plan_of(body: &str) -> Result<openseat_types::plan::Plan, openseat_types::Error> {
    let r = reg(&format!("{HEAD}def detect(bundle):\n    return None\n{body}"))?;
    let b = MemoryBundle::new().with_file("uv.lock", "version = 1\n");
    r.plan("t", &b, &Default::default(), &SpaceInfo::default(), &Platform::default())
}
#[test]
fn probe() {
    let r = Registry::builtin_with(BuiltinOptions{include_unverified_r:true, ..Default::default()});
    println!("{:#?}", r.as_ref().map(|r| r.list()));
    for body in [
        "def plan(ctx):\n    for i in range(2000000000):\n        for j in range(2000000000):\n            pass\n",
        "def plan(ctx):\n    x = []\n    for i in range(2000000000):\n        x.append('aaaaaaaaaaaaaaaaaaaaaaaaaaaaa' + str(i))\n",
        "def plan(ctx):\n    return [[i for i in range(2000000000)] for j in range(2000000000)]\n",
        "def plan(ctx):\n    s = 'aaaaaaaaaaaaaaaa'\n    for i in range(26):\n        s = s + s\n    return s\n",
        "def plan(ctx):\n    s = 'aaaaaaaaaaaaaaaa'\n    for i in range(2000000000):\n        s = s + s\n    return s\n",
        "def plan(ctx):\n    return [x for x in [1] for s in ['a' * 1000000] for i in range(2000000000) for t in [s * 1000]]\n",
    ] {
        let t = std::time::Instant::now();
        let out = plan_of(body);
        println!("---\n{body}=> {:?} in {:?}", out, t.elapsed());
    }
}
