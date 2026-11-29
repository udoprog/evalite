//! Benchmarks of every stage a computed value goes through, on
//! expressions shaped like a character sheet's. See `benches/README.md`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::BTreeMap;
use std::fmt::Write;
use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use evalite::{
    DEFAULT_FUEL, Environment, Globals, Limits, Machine, Path, Program, Structure, Type, Value,
};

const ATTRIBUTES: [&str; 9] = [
    "intelligence",
    "wits",
    "resolve",
    "strength",
    "dexterity",
    "stamina",
    "presence",
    "manipulation",
    "composure",
];

const SKILLS: [&str; 24] = [
    "academics",
    "computer",
    "crafts",
    "investigation",
    "medicine",
    "occult",
    "politics",
    "science",
    "athletics",
    "brawl",
    "drive",
    "firearms",
    "larceny",
    "stealth",
    "survival",
    "weaponry",
    "animal_ken",
    "empathy",
    "expression",
    "intimidation",
    "persuasion",
    "socialize",
    "streetwise",
    "subterfuge",
];

/// How many `bonus_N: Option<Int>` globals the sheet has.
const BONUSES: usize = 16;

/// How many entries `merits: List<Option<Int>>` has.
const MERITS: usize = 12;

/// A character sheet's declarations.
fn env() -> Environment {
    let mut env = Environment::new();

    for name in ATTRIBUTES.iter().chain(&SKILLS) {
        env.value(name, Type::int()).unwrap();
    }

    for n in 0..BONUSES {
        env.value(&format!("bonus_{n}"), Type::option(Type::int()))
            .unwrap();
    }

    env.value(
        "specialties",
        Type::record(SKILLS.map(|s| (s, Type::option(Type::int())))),
    )
    .unwrap();

    let track = || Type::record([("boxes", Type::int()), ("count", Type::list(Type::int()))]);

    env.value("health", track()).unwrap();
    env.value("willpower", track()).unwrap();
    env.value("vitae", track()).unwrap();
    env.value("blood_potency", Type::int()).unwrap();
    env.value("humanity", Type::int()).unwrap();
    env.value("size", Type::int()).unwrap();
    env.value("armor", Type::option(Type::int())).unwrap();
    env.value("merits", Type::list(Type::option(Type::int())))
        .unwrap();
    env.value("feeding", Type::list(Type::int())).unwrap();
    env.value("table", Type::list(Type::int())).unwrap();
    env.function("rating", [Type::string()], Type::int())
        .unwrap();
    env
}

/// The sheet's values, by name.
fn values() -> BTreeMap<String, Value> {
    let mut values = BTreeMap::new();

    for (n, name) in ATTRIBUTES.iter().enumerate() {
        values.insert((*name).to_owned(), Value::int(1 + n as i64 % 5));
    }

    for (n, name) in SKILLS.iter().enumerate() {
        values.insert((*name).to_owned(), Value::int(n as i64 % 4));
    }

    let some_or_none = |n: usize| {
        if n.is_multiple_of(3) {
            Value::none()
        } else {
            Value::some(Value::int(n as i64 % 3))
        }
    };

    for n in 0..BONUSES {
        values.insert(format!("bonus_{n}"), some_or_none(n));
    }

    values.insert(
        "specialties".to_owned(),
        Value::record(
            SKILLS
                .iter()
                .enumerate()
                .map(|(n, s)| (*s, some_or_none(n))),
        ),
    );

    let track = |boxes: i64| {
        Value::record([
            ("boxes", Value::int(boxes)),
            (
                "count",
                Value::list(vec![Value::int(boxes - 2), Value::int(1), Value::int(1)]),
            ),
        ])
    };

    values.insert("health".to_owned(), track(7));
    values.insert("willpower".to_owned(), track(5));
    values.insert("vitae".to_owned(), track(10));
    values.insert("blood_potency".to_owned(), Value::int(2));
    values.insert("humanity".to_owned(), Value::int(7));
    values.insert("size".to_owned(), Value::int(5));
    values.insert("armor".to_owned(), Value::some(Value::int(1)));
    values.insert(
        "merits".to_owned(),
        Value::list((0..MERITS).map(some_or_none)),
    );
    values.insert("feeding".to_owned(), Value::list((0..11).map(Value::int)));
    values.insert(
        "table".to_owned(),
        Value::list((0..64).map(|n| Value::int(n * 3))),
    );
    values
}

/// The caller's `rating(String)`: a trait's rating, by name.
fn host(name: &str, args: Vec<Value>) -> Result<Value, String> {
    match (name, args.as_slice()) {
        ("rating", [name]) => match name.as_str() {
            Some(_) => Ok(Value::int(3)),
            None => Err("wrong arguments to rating".to_owned()),
        },
        _ => Err(format!("no function {name}")),
    }
}

/// The sum of `terms` values, cycling through attributes, skills and
/// optional bonuses, as long as the default fuel allows.
fn long(terms: usize) -> String {
    let mut out = String::new();

    for n in 0..terms {
        if n > 0 {
            out.push_str(" + ");
        }

        match n % 3 {
            0 => out.push_str(ATTRIBUTES[n % ATTRIBUTES.len()]),
            1 => out.push_str(SKILLS[n % SKILLS.len()]),
            _ => write!(out, "bonus_{}.unwrap_or(0)", n % BONUSES).unwrap(),
        }
    }

    out
}

/// `depth` nested parentheses, each adding a value to what it holds, as
/// deep as the default `max_depth` allows.
fn deep(depth: usize) -> String {
    let mut out = String::new();

    for n in 0..depth {
        write!(out, "{} + (", ATTRIBUTES[n % ATTRIBUTES.len()]).unwrap();
    }

    out.push_str("blood_potency");

    for _ in 0..depth {
        out.push(')');
    }

    out
}

/// The single expressions, smallest first.
fn cases() -> Vec<(&'static str, String)> {
    let unwraps = (0..BONUSES)
        .map(|n| format!("bonus_{n}.unwrap_or(0)"))
        .collect::<Vec<_>>()
        .join(" + ");

    let tests = (0..BONUSES)
        .map(|n| {
            if n.is_multiple_of(2) {
                format!("bonus_{n}.is_none()")
            } else {
                format!("bonus_{n}.is_some()")
            }
        })
        .collect::<Vec<_>>()
        .join(" || ");

    let options = (0..8)
        .map(|n| format!("bonus_{n}"))
        .collect::<Vec<_>>()
        .join(", ");

    vec![
        ("pool", "dexterity + athletics + 2".to_owned()),
        (
            "pool_specialty",
            "strength + brawl + specialties.brawl.unwrap_or(0) + bonus_1.unwrap_or(0)".to_owned(),
        ),
        ("unwrap_or_16", unwraps),
        ("is_none_16", tests),
        (
            "get_literal",
            "[0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5].get(blood_potency).unwrap_or(0)".to_owned(),
        ),
        (
            "get_global",
            "feeding.get(blood_potency).unwrap_or(0) + table.get(humanity).unwrap_or(0)".to_owned(),
        ),
        ("host", r#"blood_potency + rating("Essence")"#.to_owned()),
        (
            "track",
            "health.boxes - health.count[1] - health.count[2] - willpower.count[1]".to_owned(),
        ),
        (
            "clamp_chain",
            "Int::min(Int::max(strength + brawl - armor.unwrap_or(0), 0), 5).clamp(0, 10).max(size).min(humanity) + Int::max(wits, composure, 1)"
                .to_owned(),
        ),
        (
            "option_list",
            format!(
                "[{options}][blood_potency].unwrap_or(0) + merits[3].unwrap_or(0) + merits[4].unwrap_or(0)"
            ),
        ),
        ("long", long(370)),
        ("deep", deep(31)),
    ]
}

/// A whole sheet's computed values: pools for each attribute and skill
/// pair a sheet shows, derived traits, and the cases above.
fn sheet() -> Vec<String> {
    let mut out = Vec::new();

    for (n, skill) in SKILLS.iter().enumerate() {
        let attribute = ATTRIBUTES[n % ATTRIBUTES.len()];
        out.push(format!(
            "{attribute} + {skill} + specialties.{skill}.unwrap_or(0) + bonus_{}.unwrap_or(0)",
            n % BONUSES
        ));
        out.push(format!("{skill} == 0 && specialties.{skill}.is_none()"));
        out.push(format!(
            "Int::max({attribute} + {skill} - health.count[1], 0)"
        ));
    }

    for (n, attribute) in ATTRIBUTES.iter().enumerate() {
        out.push(format!(
            "{attribute}.clamp(1, 5) + bonus_{}.unwrap_or(0)",
            n % BONUSES
        ));
    }

    out.extend(
        [
            "stamina + size",
            "health.boxes - health.count[1] - health.count[2]",
            "resolve + composure",
            "willpower.boxes - willpower.count[1]",
            "Int::min(dexterity, wits) + athletics",
            "Int::min(wits, dexterity) + armor.unwrap_or(0)",
            "size + strength + dexterity",
            "[10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20].get(blood_potency).unwrap_or(10)",
            "feeding.get(blood_potency).unwrap_or(0)",
            "table.get(humanity).unwrap_or(0) + 1",
            "vitae.boxes - vitae.count[1]",
            "humanity >= 5 || bonus_3.is_some()",
            "merits[0].unwrap_or(0) + merits[1].unwrap_or(0) + merits[2].unwrap_or(0)",
            "blood_potency * 2 + 1",
            "(strength + stamina) / 2",
        ]
        .map(str::to_owned),
    );

    out.extend(cases().into_iter().map(|(_, e)| e));
    out
}

/// A program, compiled and stored.
struct Prepared {
    program: Program,
    bytes: Vec<u8>,
}

fn prepare(source: &str, env: &Environment, globals: &Globals) -> Prepared {
    let program = evalite::compile(source, env).unwrap_or_else(|e| panic!("{source}: {e}"));
    let bytes = program.to_bytes().unwrap();
    let prepared = Prepared { program, bytes };

    // Every benchmark must run within the default limits.
    let mut machine = Machine::new(Limits::new());
    let outcome = evaluate(&mut machine, globals, &prepared);
    assert!(outcome.steps() <= DEFAULT_FUEL, "{source}");
    prepared
}

/// A store of `env` with each of `values` set, as a sheet's are once.
fn store(env: &Environment, values: &BTreeMap<String, Value>) -> Globals {
    let mut globals = Globals::new(env);

    for (name, value) in values {
        globals.set(name, value).unwrap();
    }

    globals
}

/// Load and run one program over the sheet's store.
fn evaluate(machine: &mut Machine, globals: &Globals, prepared: &Prepared) -> evalite::Outcome {
    machine
        .load(&prepared.program, globals)
        .unwrap()
        .run_with(&mut host)
        .unwrap()
}

fn stages(c: &mut Criterion) {
    let env = env();
    let globals = store(&env, &values());

    for (name, source) in cases() {
        let prepared = prepare(&source, &env, &globals);
        let mut group = c.benchmark_group(format!("stage/{name}"));

        group.bench_function("compile", |b| {
            b.iter(|| evalite::compile(black_box(&source), &env).unwrap())
        });

        group.bench_function("from_bytes", |b| {
            b.iter(|| Program::from_bytes(black_box(&prepared.bytes)).unwrap())
        });

        let mut machine = Machine::new(Limits::new());

        group.bench_function("load", |b| {
            b.iter(|| {
                machine
                    .load(black_box(&prepared.program), &globals)
                    .unwrap();
            })
        });

        group.bench_function("load_run", |b| {
            b.iter(|| evaluate(&mut machine, &globals, black_box(&prepared)))
        });

        group.bench_function("end_to_end", |b| {
            b.iter(|| {
                let program = evalite::compile(black_box(&source), &env).unwrap();
                let run = machine.load(&program, &globals).unwrap();
                run.run_with(&mut host).unwrap()
            })
        });

        group.finish();
    }
}

/// What reading a result back into a [`Value`] costs: a value read whole
/// against the same value reduced to one `Int` by one more instruction.
fn read(c: &mut Criterion) {
    let env = env();
    let globals = store(&env, &values());
    let mut group = c.benchmark_group("read");
    let mut machine = Machine::new(Limits::new());

    for source in [
        "table",
        "table.len()",
        "specialties",
        "specialties.brawl.unwrap_or(0)",
        "merits",
        "merits.len()",
    ] {
        let prepared = prepare(source, &env, &globals);

        group.bench_with_input(BenchmarkId::from_parameter(source), &prepared, |b, p| {
            b.iter(|| evaluate(&mut machine, &globals, black_box(p)))
        });
    }

    group.finish();
}

/// A result read in place ([`evalite::Run::run_ref`]), each by what a host
/// reads of it, against `read/*`, which builds the whole value.
fn read_ref(c: &mut Criterion) {
    let env = env();
    let globals = store(&env, &values());
    let mut group = c.benchmark_group("read_ref");
    let mut machine = Machine::new(Limits::new());

    type Inspect = fn(evalite::ValueRef<'_>) -> Option<i64>;

    let cases: [(&str, &str, Inspect); 5] = [
        ("table", "table[10]", |v| v.index(10)?.as_int()),
        ("table", "table.sum", |v| {
            v.items().map(|i| i.as_int()).sum()
        }),
        ("table", "table.to_value", |v| {
            v.to_value()?.as_list().map(|l| l.len() as i64)
        }),
        ("specialties", "specialties.brawl", |v| {
            v.field("brawl")?.option()?.map_or(Some(0), |b| b.as_int())
        }),
        ("merits", "merits[3]", |v| {
            v.index(3)?.option()?.map_or(Some(0), |m| m.as_int())
        }),
    ];

    for (source, name, inspect) in cases {
        let prepared = prepare(source, &env, &globals);

        group.bench_with_input(BenchmarkId::from_parameter(name), &prepared, |b, p| {
            b.iter(|| {
                let run = machine.load(&p.program, &globals).unwrap();
                let outcome = run.run_ref_with(&mut host).unwrap();
                inspect(black_box(outcome.value())).unwrap()
            })
        });
    }

    group.finish();
}

/// A whole sheet: every computed value of one character, from source, from
/// stored bytes, and evaluated from compiled programs.
fn whole_sheet(c: &mut Criterion) {
    let env = env();
    let values = values();
    let globals = store(&env, &values);
    let sources = sheet();
    let prepared = sources
        .iter()
        .map(|s| prepare(s, &env, &globals))
        .collect::<Vec<_>>();

    let mut group = c.benchmark_group("sheet");
    group.throughput(Throughput::Elements(sources.len() as u64));

    // A host compiles a sheet's values in a row, with one session.
    let mut session = evalite::Session::new();

    group.bench_function("compile", |b| {
        b.iter(|| {
            for source in &sources {
                black_box(session.compile(black_box(source), &env).unwrap());
            }
        })
    });

    group.bench_function("from_bytes", |b| {
        b.iter(|| {
            for p in &prepared {
                black_box(Program::from_bytes(black_box(&p.bytes)).unwrap());
            }
        })
    });

    let mut machine = Machine::new(Limits::new());

    group.bench_function("evaluate", |b| {
        b.iter(|| {
            for p in &prepared {
                black_box(evaluate(&mut machine, &globals, black_box(p)));
            }
        })
    });

    // Setting every value of the sheet in a new store, which a sheet does
    // once rather than once a formula.
    group.bench_function("set", |b| {
        b.iter(|| black_box(store(&env, black_box(&values))))
    });

    group.finish();
}

/// How many entries the characterize sheet's `catalog` map has.
const CATALOG: i64 = 10_000;

/// How many formulas the characterize sheet computes.
const FORMULAS: usize = 400;

/// The characterize sheet: the sheet's declarations and a large `catalog`
/// of entries by id.
fn characterize_env() -> Environment {
    let mut env = env();
    let entry = Type::record([("dice", Type::int()), ("rank", Type::int())]);
    env.value("catalog", Type::map(Type::int(), entry)).unwrap();
    env
}

/// The characterize sheet's values: the sheet's and the catalog.
fn characterize_values() -> BTreeMap<String, Value> {
    let mut values = values();
    let entry = |n: i64| Value::record([("dice", Value::int(n % 5)), ("rank", Value::int(n % 3))]);

    values.insert(
        "catalog".to_owned(),
        Value::map((0..CATALOG).map(|n| (Value::int(n), entry(n)))),
    );
    values
}

/// Many small formulas, each reading a few of the sheet's values, a
/// quarter of them one entry of the catalog.
fn characterize_formulas() -> Vec<String> {
    (0..FORMULAS)
        .map(|n| {
            let attribute = ATTRIBUTES[n % ATTRIBUTES.len()];
            let skill = SKILLS[n % SKILLS.len()];

            match n % 4 {
                0 => format!("{attribute} + {skill}"),
                1 => format!("{attribute} + {skill} + specialties.{skill}.unwrap_or(0)"),
                2 => format!("catalog[{}].dice + {attribute}", (n as i64 * 37) % CATALOG),
                _ => format!("bonus_{}.unwrap_or(0) + {skill} * 2", n % BONUSES),
            }
        })
        .collect()
}

/// A sheet as characterize computes one: one store, set once, and many
/// small formulas over it, each loaded and run.
fn characterize(c: &mut Criterion) {
    let env = characterize_env();
    let values = characterize_values();
    let globals = store(&env, &values);
    let prepared = characterize_formulas()
        .iter()
        .map(|s| prepare(s, &env, &globals))
        .collect::<Vec<_>>();

    let mut group = c.benchmark_group("characterize");
    group.throughput(Throughput::Elements(prepared.len() as u64));
    let mut machine = Machine::new(Limits::new());

    group.bench_function("evaluate", |b| {
        b.iter(|| {
            for p in &prepared {
                black_box(evaluate(&mut machine, &globals, black_box(p)));
            }
        })
    });

    group.finish();
}

/// The lengths, in bytes, of the strings `string/*` reads back.
const STRINGS: [usize; 3] = [12, 256, 4096];

/// Reading a string back from a run: `read` loads and runs a program whose
/// value is a string in the store, `read_ref` reads it in place, and
/// `copy` and `utf8` time the two parts of reading it on their own, as
/// `memory::copy_string` does them: the words copied out into bytes, and
/// the bytes checked as UTF-8.
fn strings(c: &mut Criterion) {
    let mut env = Environment::new();
    let text = |len: usize| "evalite ".chars().cycle().take(len).collect::<String>();

    for len in STRINGS {
        env.value(&format!("s{len}"), Type::string()).unwrap();
    }

    let mut globals = Globals::new(&env);

    for len in STRINGS {
        globals
            .set(&format!("s{len}"), &Value::string(text(len)))
            .unwrap();
    }

    let mut group = c.benchmark_group("string");
    let mut machine = Machine::new(Limits::new());

    for len in STRINGS {
        let prepared = prepare(&format!("s{len}"), &env, &globals);

        group.bench_with_input(BenchmarkId::new("read", len), &prepared, |b, p| {
            b.iter(|| evaluate(&mut machine, &globals, black_box(p)))
        });

        group.bench_with_input(BenchmarkId::new("read_ref", len), &prepared, |b, p| {
            b.iter(|| {
                let run = machine.load(&p.program, &globals).unwrap();
                let outcome = run.run_ref().unwrap();
                outcome.value().string().unwrap().len()
            })
        });

        let words: Vec<[u8; 8]> = text(len)
            .as_bytes()
            .chunks(8)
            .map(|c| {
                let mut word = [0; 8];
                word[..c.len()].copy_from_slice(c);
                word
            })
            .collect();

        group.bench_with_input(BenchmarkId::new("copy", len), &words, |b, words| {
            b.iter(|| {
                let mut bytes = Vec::with_capacity(len);

                for word in black_box(words) {
                    bytes.extend_from_slice(word);
                }

                bytes.truncate(len);
                bytes
            })
        });

        let bytes = text(len).into_bytes();

        group.bench_with_input(BenchmarkId::new("utf8", len), &bytes, |b, bytes| {
            b.iter(|| std::str::from_utf8(black_box(bytes)).is_ok())
        });
    }

    group.finish();
}

/// How many entries the map `update/*` changes has.
const ENTRIES: i64 = 100_000;

/// How many single-entry updates `update/*` makes of it.
const UPDATES: i64 = 1_000;

/// Updates of single entries of a large map in a store, against
/// rebuilding the map and setting it whole, which is what a host without
/// in-place updates does for each.
fn update(c: &mut Criterion) {
    let mut env = Environment::new();
    let entry = Type::record([("dice", Type::int()), ("rank", Type::int())]);
    env.value("catalog", Type::map(Type::int(), entry)).unwrap();

    let entry = |n: i64| Value::record([("dice", Value::int(n % 5)), ("rank", Value::int(n % 3))]);
    // Even keys, so an odd one is inserted between two.
    let catalog = |changed: i64| {
        Value::map((0..ENTRIES).map(|n| {
            let value = if n == changed { entry(n + 1) } else { entry(n) };
            (Value::int(n * 2), value)
        }))
    };

    let mut globals = Globals::new(&env);
    globals.set("catalog", &catalog(-1)).unwrap();
    let key = |n: i64| (n * 7919) % ENTRIES;

    let mut group = c.benchmark_group("update");
    group.sample_size(10);
    group.throughput(Throughput::Elements(UPDATES as u64));

    // A field of an entry, written in place.
    group.bench_function("set_at", |b| {
        b.iter(|| {
            for n in 0..UPDATES {
                let path = Path::value("catalog").int_key(key(n) * 2).field("dice");
                globals.set_at(&path, &Value::int(n)).unwrap();
            }
        })
    });

    // A whole entry inserted between two, moving the entries after it, then
    // removed, moving them back: half an update each.
    group.bench_function("insert_remove", |b| {
        b.iter(|| {
            for n in 0..UPDATES / 2 {
                let path = Path::value("catalog").int_key(key(n) * 2 + 1);
                globals.insert(&path, &entry(n)).unwrap();
                black_box(globals.remove(&path).unwrap());
            }
        })
    });

    // A whole entry set by key, as `insert` of a key the map has.
    group.bench_function("insert_existing", |b| {
        b.iter(|| {
            for n in 0..UPDATES {
                let path = Path::value("catalog").int_key(key(n) * 2);
                globals.insert(&path, &entry(n)).unwrap();
            }
        })
    });

    group.finish();

    // One update the other way: the map rebuilt with the entry changed,
    // then set whole. Its time is per update, so compare it with the
    // others' divided by UPDATES.
    let mut group = c.benchmark_group("update");
    group.sample_size(10);
    group.throughput(Throughput::Elements(1));

    group.bench_function("set_whole", |b| {
        let mut n = 0;

        b.iter(|| {
            n += 1;
            globals.set("catalog", &catalog(key(n))).unwrap();
        })
    });

    group.finish();
}

/// What an editor does with a sheet: highlight its sources, parse them
/// into structures, and complete a hole.
fn editing(c: &mut Criterion) {
    let env = env();
    let sources = sheet();
    let mut group = c.benchmark_group("edit");

    group.bench_function("highlight", |b| {
        b.iter(|| {
            for source in &sources {
                black_box(evalite::highlight::highlight(black_box(source)).count());
            }
        })
    });

    group.bench_function("from_text", |b| {
        b.iter(|| {
            for source in &sources {
                black_box(Structure::from_text(black_box(source)).unwrap());
            }
        })
    });

    for (name, text) in [
        ("value", "strength + _"),
        ("member", "specialties._"),
        ("method", "bonus_1._"),
    ] {
        let s = Structure::from_text(text).unwrap();
        let hole = s.holes()[0];
        let int = Type::int();

        group.bench_function(BenchmarkId::new("complete", name), |b| {
            b.iter(|| black_box(s.complete(&env, hole, Some(&int)).unwrap()))
        });
    }

    group.finish();
}

/// The sizes `scale/*` grows a value or a source through, to find work that
/// grows faster than they do: each case's time over its throughput should
/// stay flat.
const SIZES: [usize; 3] = [1_000, 10_000, 100_000];

/// A map of `n` entries of a two-field record, by `Int` key.
fn record_map(n: usize, shift: i64) -> Value {
    Value::map((0..n as i64).map(|k| {
        let entry = Value::record([
            ("dice", Value::int((k + shift) % 5)),
            ("rank", Value::int(k % 3)),
        ]);
        (Value::int(k), entry)
    }))
}

/// The store and values at scale: large maps and records, many globals.
fn scale(c: &mut Criterion) {
    let mut env = Environment::new();
    let entry = Type::record([("dice", Type::int()), ("rank", Type::int())]);
    env.value("catalog", Type::map(Type::int(), entry)).unwrap();

    let mut group = c.benchmark_group("scale");
    group.sample_size(10);

    for n in SIZES {
        let maps = [record_map(n, 0), record_map(n, 1)];
        let mut globals = Globals::new(&env);
        globals.set("catalog", &maps[0]).unwrap();
        group.throughput(Throughput::Elements(n as u64));

        // A whole map set over one of the same size, as a host syncing a
        // sheet does.
        group.bench_function(BenchmarkId::new("set_map", n), |b| {
            let mut i = 0;

            b.iter(|| {
                i += 1;
                globals.set("catalog", &maps[i % 2]).unwrap();
            })
        });

        group.bench_function(BenchmarkId::new("get_map", n), |b| {
            b.iter(|| black_box(globals.get("catalog").unwrap()))
        });

        // Every entry's field read in place, against building the map with
        // `get` above.
        group.bench_function(BenchmarkId::new("view_sum", n), |b| {
            b.iter(|| {
                let catalog = globals.get_ref("catalog").unwrap();
                let sum: i64 = catalog
                    .entries()
                    .filter_map(|(_, entry)| entry.field("dice")?.as_int())
                    .sum();
                black_box(sum)
            })
        });

        // One entry's field, by path and in place.
        let key = Value::int(n as i64 / 2);
        let dice = Path::value("catalog").int_key(n as i64 / 2).field("dice");

        group.bench_function(BenchmarkId::new("get_at_key", n), |b| {
            b.iter(|| black_box(globals.get_at(black_box(&dice)).unwrap()))
        });

        group.bench_function(BenchmarkId::new("view_key", n), |b| {
            b.iter(|| {
                let catalog = globals.get_ref("catalog").unwrap();
                let entry = catalog.key(black_box(&key)).unwrap();
                black_box(entry.field("dice").unwrap().as_int().unwrap())
            })
        });

        // Reading a whole map from a run.
        let program = evalite::compile("catalog", &env).unwrap();
        let mut machine = Machine::new(Limits::new().fuel(u64::MAX));

        group.bench_function(BenchmarkId::new("run_map", n), |b| {
            b.iter(|| {
                let run = machine.load(&program, &globals).unwrap();
                black_box(run.run().unwrap())
            })
        });

        // Pushing every entry onto a list from empty.
        let mut list_env = Environment::new();
        list_env.value("log", Type::list(Type::int())).unwrap();
        let mut log = Globals::new(&list_env);

        group.bench_function(BenchmarkId::new("push", n), |b| {
            b.iter(|| {
                log.set("log", &Value::list([])).unwrap();

                for k in 0..n as i64 {
                    log.push(&Path::value("log"), &Value::int(k)).unwrap();
                }
            })
        });
    }

    // A record of many fields: set whole, one field set, one read.
    for n in [16usize, 256, 1024] {
        let mut env = Environment::new();
        let names = (0..n).map(|k| format!("f{k:04}")).collect::<Vec<_>>();
        env.value(
            "wide",
            Type::record(names.iter().map(|f| (f.as_str(), Type::int()))),
        )
        .unwrap();
        let value = Value::record(names.iter().map(|f| (f.as_str(), Value::int(1))));
        let mut globals = Globals::new(&env);
        globals.set("wide", &value).unwrap();
        let last = Path::value("wide").field(names[n - 1].clone());
        group.throughput(Throughput::Elements(n as u64));

        group.bench_function(BenchmarkId::new("record_set", n), |b| {
            b.iter(|| globals.set("wide", black_box(&value)).unwrap())
        });

        group.bench_function(BenchmarkId::new("record_get", n), |b| {
            b.iter(|| black_box(globals.get("wide").unwrap()))
        });

        group.throughput(Throughput::Elements(1));

        group.bench_function(BenchmarkId::new("record_set_at", n), |b| {
            b.iter(|| globals.set_at(black_box(&last), &Value::int(2)).unwrap())
        });
    }

    // Many globals: a store made and every value set, then one program
    // reading one of them loaded into a new store, as a host making a
    // store per sheet does.
    for n in [100usize, 1_000, 10_000] {
        let mut env = Environment::new();
        let names = (0..n).map(|k| format!("g{k}")).collect::<Vec<_>>();

        for name in &names {
            env.value(name, Type::int()).unwrap();
        }

        group.throughput(Throughput::Elements(n as u64));

        group.bench_function(BenchmarkId::new("globals_set", n), |b| {
            b.iter(|| {
                let mut globals = Globals::new(&env);

                for (k, name) in names.iter().enumerate() {
                    globals.set(name, &Value::int(k as i64)).unwrap();
                }

                black_box(globals)
            })
        });

        let mut full = Globals::new(&env);

        for (k, name) in names.iter().enumerate() {
            full.set(name, &Value::int(k as i64)).unwrap();
        }

        group.bench_function(BenchmarkId::new("globals_clone", n), |b| {
            b.iter(|| black_box(full.clone()))
        });

        let program = evalite::compile(&format!("{} + 1", names[n / 2]), &env).unwrap();
        let mut machine = Machine::new(Limits::new());

        group.bench_function(BenchmarkId::new("globals_load", n), |b| {
            b.iter(|| {
                let globals = Globals::new(&env);
                black_box(machine.load(&program, &globals).is_ok())
            })
        });
    }

    group.finish();
}

/// An editor at keystroke rate over sources of growing length: each
/// analysis the playground runs per keystroke, of the whole source.
fn editing_scale(c: &mut Criterion) {
    let env = env();
    let options = evalite::Options::new();
    let mut group = c.benchmark_group("edit_scale");
    group.sample_size(20);

    for terms in [64usize, 1_000, 4_000] {
        let source = long(terms);
        assert!(source.len() <= evalite::DEFAULT_MAX_LEN, "{}", source.len());
        let holed = format!("{source} + _");
        let member = format!("{source} + specialties._");
        group.throughput(Throughput::Bytes(source.len() as u64));

        group.bench_function(BenchmarkId::new("highlight", terms), |b| {
            b.iter(|| black_box(evalite::highlight::highlight(black_box(&source)).count()))
        });

        group.bench_function(BenchmarkId::new("from_text", terms), |b| {
            b.iter(|| black_box(Structure::from_text(black_box(&source)).unwrap()))
        });

        group.bench_function(BenchmarkId::new("references", terms), |b| {
            b.iter(|| black_box(evalite::references(black_box(&source), &env, &options).unwrap()))
        });

        let rename = evalite::Rewrite::new(Path::value("strength"), Path::value("might"));

        group.bench_function(BenchmarkId::new("rewrite", terms), |b| {
            b.iter(|| {
                black_box(evalite::rewrite(black_box(&source), &env, &rename, &options).unwrap())
            })
        });

        let int = Type::int();

        // A keystroke's completion: the text parsed into a structure with
        // its hole, then completed.
        group.bench_function(BenchmarkId::new("complete_value", terms), |b| {
            b.iter(|| {
                let s = Structure::from_text(black_box(&holed)).unwrap();
                let hole = *s.holes().last().unwrap();
                black_box(s.complete(&env, hole, Some(&int)).unwrap())
            })
        });

        group.bench_function(BenchmarkId::new("complete_member", terms), |b| {
            b.iter(|| {
                let s = Structure::from_text(black_box(&member)).unwrap();
                let hole = *s.holes().last().unwrap();
                black_box(s.complete(&env, hole, Some(&int)).unwrap())
            })
        });

        group.bench_function(BenchmarkId::new("to_text", terms), |b| {
            let s = Structure::from_text(&source).unwrap();
            b.iter(|| black_box(s.to_text()))
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    stages,
    read,
    whole_sheet,
    characterize,
    strings,
    read_ref,
    update,
    editing,
    scale,
    editing_scale
);
criterion_main!(benches);
