use super::*;

#[cfg(test)]
mod tests_keys {
    use super::{Fact, MAX_TOKEN, Role, fact_line, normalize_key, surface_facts};
    use std::collections::BTreeSet;

    #[test]
    fn keys_normalize_per_kind() {
        let cases = [
            ("http:get:/api/orders/{id}", Some("http:GET:/api/orders/*")),
            ("http:POST:/orders/<int:id>/", Some("http:POST:/orders/*")),
            ("http:ANY:/x/:id", Some("http:*:/x/*")),
            ("http:GET:orders", None),
            ("sql:table:Public.Orders", Some("sql:table:orders")),
            ("sql:table:\"Orders\"", Some("sql:table:orders")),
            ("sql:col:Orders.Total", Some("sql:col:orders.total")),
            ("sql:table:1bad", None),
            ("sql:view:x", None),
            ("env:STRIPE_KEY", Some("env:STRIPE_KEY")),
            ("env:bad-name", None),
            ("event:order.created", Some("event:order.created")),
            ("script:NPM:build", Some("script:npm:build")),
            ("contract:Quote", Some("contract:Quote")),
            ("contract:bad name", None),
            ("nope:x", None),
            ("env:", None),
            ("", None),
        ];
        for (raw, want) in cases {
            assert_eq!(normalize_key(raw).as_deref(), want, "{raw}");
        }
        let long = format!("event:{}", "x".repeat(MAX_TOKEN));
        assert_eq!(normalize_key(&long), None);
    }

    #[test]
    fn surface_lines_become_facts() {
        let f = surface_facts(
            "table orders(id int)\nprovides sql:table:Orders\nconsumes env:STRIPE_KEY\nprovides bogus\nconsumes  env:A B",
        );
        let want: BTreeSet<Fact> = [
            Fact {
                role: Role::Provides,
                key: "sql:table:orders".into(),
            },
            Fact {
                role: Role::Consumes,
                key: "env:STRIPE_KEY".into(),
            },
        ]
        .into_iter()
        .collect();
        assert_eq!(f, want);
        assert_eq!(fact_line(Role::Provides, "env:X"), "provides env:X");
    }
}

#[cfg(test)]
mod fixtures {
    use sace_model::{Container, Contract, Snapshot, SymbolId, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    pub(super) fn sym(id: &str, language: &str, body: &str, surface: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: format!("ctr_{id}"),
            parent_id: None,
            visibility: "public".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, surface),
            refs: BTreeSet::new(),
            order_rank: 1024,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    pub(super) fn snap(syms: Vec<SymbolVersion>, paths: &[(&str, &str)]) -> Snapshot {
        let mut containers = BTreeMap::new();
        for sv in &syms {
            let path = paths
                .iter()
                .find(|(id, _)| *id == sv.symbol_id)
                .map_or_else(
                    || format!("{}.src", sv.symbol_id),
                    |(_, p)| (*p).to_string(),
                );
            let c: &mut Container =
                containers
                    .entry(sv.container_id.clone())
                    .or_insert_with(|| {
                        let mut c = Container::new(
                            sv.container_id.clone(),
                            sv.language.clone(),
                            "module",
                            path,
                            false,
                        );
                        c.members.clear();
                        c
                    });
            c.members.push(sv.symbol_id.clone());
        }
        let symbols = syms.into_iter().map(|s| (s.symbol_id.clone(), s)).collect();
        Snapshot::from_maps(symbols, containers)
    }

    pub(super) fn ids(list: &[&str]) -> BTreeSet<SymbolId> {
        list.iter().map(|s| (*s).to_string()).collect()
    }
}

#[cfg(test)]
mod tests_rules {
    use super::{MAX_RULES, MAX_RULES_BYTES, builtin_rules, parse_rules};

    #[test]
    fn builtin_rules_parse() {
        let rules = builtin_rules();
        assert_eq!(rules.len(), 4);
        assert!(
            rules
                .iter()
                .all(|r| r.origin.is_none() && !r.prefixes.is_empty())
        );
    }

    #[test]
    fn malformed_rules_fail_closed_with_diagnostics() {
        let bad = [
            ("[server]\nport = 1\n", "only `[[rule]]`"),
            ("name = \"x\"\n", "must follow"),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"event\"\n",
                "missing `prefix`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"eats\"\nkind = \"event\"\nprefix = \"a(\"\n",
                "unknown role",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"queue\"\nprefix = \"a(\"\n",
                "unknown kind",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"a(\"\nregex = \".*\"\n",
                "unknown key `regex`",
            ),
            ("[[rule]]\nname = \"x\"\nname = \"y\"\n", "duplicate key"),
            ("[[rule]]\nname = \"x\nrole = 1\n", "unterminated string"),
            (
                "[[rule]]\nname = \"x\"\nprefixes = [\"a\", 1]\n",
                "only hold strings",
            ),
            (
                "[[rule]]\nname = \"x\"\nprefixes = [\"a\"\n",
                "expected `,` or `]`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"http\"\nprefix = \"x.{method}(\"\n",
                "needs a non-empty `methods`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"script\"\nprefix = \"run(\"\n",
                "need a `runner`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"a(\"\nmount = \"b(\"\n",
                "only allowed on `http`",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"a(\" junk\n",
                "unexpected text",
            ),
            (
                "[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"a(\"\n[[rule]]\nname = \"x\"\nrole = \"consumes\"\nkind = \"env\"\nprefix = \"b(\"\n",
                "duplicate rule name",
            ),
            ("[[rule]]\nname = \"\"\"x\"\"\"\n", "multi-line strings"),
            ("[[rule]]\nname = \"a\\qb\"\n", "unsupported escape"),
        ];
        for (text, want) in bad {
            let errs = parse_rules(text).expect_err(text);
            assert!(
                errs.iter().any(|e| e.message.contains(want)),
                "{text:?}: {errs:?}"
            );
        }
        let huge = "#".repeat(MAX_RULES_BYTES + 1);
        assert!(parse_rules(&huge).is_err());
        let many = "[[rule]]\n".repeat(MAX_RULES + 1);
        assert!(parse_rules(&many).is_err());
    }
}

#[cfg(test)]
mod tests_repo {
    use super::fixtures::{ids, snap, sym};
    use super::{RULES_PATH, repo_rules, validate_rules};

    #[test]
    fn malformed_file_is_reported_on_the_symbol_holding_the_error() {
        // A malformed file applies NO repo rules and is reported on the symbol holding the error.
        let mut head = sym(
            "cfg_a",
            "config",
            "[[rule]]\nname = \"a\"\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"pub(\"\n",
            "t",
        );
        head.container_id = "ctr_rules".into();
        let mut tail = sym(
            "cfg_b",
            "config",
            "[[rule]]\nname = \"b\"\nrole = \"provides\"\nkind = \"event\"\nprefix = \"sub(\"\ncolor = \"red\"\n",
            "t",
        );
        tail.container_id = "ctr_rules".into();
        tail.order_rank = 2048;
        let s = snap(
            vec![
                head,
                tail,
                sym("p", "typescript", "pub('t')", "p"),
                sym("q", "typescript", "sub('t')", "q"),
            ],
            &[("cfg_a", RULES_PATH)],
        );
        assert!(repo_rules(&s).is_empty());
        let d = validate_rules(&s, &ids(&["cfg_a"]));
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].symbol_id, "cfg_b");
        assert_eq!(d[0].line, 1);
        assert!(d[0].message.contains("unknown key `color`"), "{d:?}");
        assert!(
            validate_rules(&s, &ids(&["p"])).is_empty(),
            "only when the file is checked"
        );
    }
}

#[cfg(test)]
mod tests_match {
    use super::fixtures::sym;
    use super::{builtin_rules, facts, parse_rules, sql_tables_in_text, sql_tables_of_statement};
    use std::collections::BTreeSet;

    #[test]
    fn nest_and_express_routes_with_mounts() {
        let rules = builtin_rules();
        assert_eq!(rules.len(), 4);
        let nest = sym(
            "nest",
            "typescript",
            "@Controller('orders')\nexport class OrdersController {\n  @Get()\n  list() {}\n  @Get(':id')\n  one() {}\n  @Post()\n  create() {}\n}",
            "class",
        );
        let keys: BTreeSet<String> = facts(&nest, &rules).into_iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            [
                "http:GET:/orders",
                "http:GET:/orders/*",
                "http:POST:/orders"
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        let express = sym(
            "ex",
            "javascript",
            "router.get(\"/users/:id\", show);\napp.all('/health', ok);\napp.get('port');",
            "init",
        );
        let keys: BTreeSet<String> = facts(&express, &rules).into_iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            ["http:*:/health", "http:GET:/users/*"]
                .into_iter()
                .map(String::from)
                .collect()
        );
        // Rules are language-filtered: the same text in Python derives nothing.
        let py = sym("py", "python", "app.get('/users')\nprocess.env.X", "x");
        assert!(facts(&py, &rules).is_empty());
    }

    #[test]
    fn hostile_inputs_stay_linear_and_bounded() {
        let rules = builtin_rules();
        // A huge run of prefixes with unterminated literals: no panic, no facts, linear time.
        let body = "process.env[\"".repeat(20_000) + &"app.get(`".repeat(20_000);
        let sv = sym("h", "typescript", &body, "h");
        assert!(facts(&sv, &rules).is_empty());
        // Deep / unbalanced quoting and multi-byte text never panics on char boundaries.
        let odd = "é'\"`\\".repeat(5_000) + "SELECT * FROM ünï; app.get('/ü/é')";
        let sv = sym("o", "typescript", &odd, "o");
        let _ = facts(&sv, &rules);
        assert!(parse_rules(&"[[rule]]\nprefixes = [".repeat(5_000)).is_err());
        assert!(parse_rules("\u{0}\u{1}[[").is_err());
    }

    #[test]
    fn sql_literals_yield_table_keys() {
        let cases: [(&str, &[&str]); 8] = [
            ("SELECT * FROM orders WHERE id = $1", &["sql:table:orders"]),
            (
                "select a.x from Orders a, line_items b where a.id = b.oid",
                &["sql:table:line_items", "sql:table:orders"],
            ),
            (
                "INSERT INTO audit_log (a, b) VALUES (1, 2)",
                &["sql:table:audit_log"],
            ),
            ("UPDATE \"Users\" SET name = $1", &["sql:table:users"]),
            ("DELETE FROM sessions", &["sql:table:sessions"]),
            (
                "SELECT * FROM unnest($1) JOIN tags ON true",
                &["sql:table:tags"],
            ),
            ("SELECT * FROM (SELECT 1) t", &[]),
            ("Updated from the server", &[]),
        ];
        for (sql, want) in cases {
            let got = sql_tables_of_statement(sql);
            let want: BTreeSet<String> = want.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(got, want, "{sql}");
        }
        let ts = "// SELECT * FROM commented\nconst q = `\n  SELECT id\n  FROM orders\n`;\nconst m = 'from where';\n/* DELETE FROM gone */\nconst u = \"UPDATE carts SET x = 1\";";
        assert_eq!(
            sql_tables_in_text(ts),
            ["sql:table:carts", "sql:table:orders"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }
}

#[cfg(test)]
mod tests_link {
    use super::fixtures::{ids, snap, sym};
    use super::{RULES_PATH, consumer_edges, link_all, repo_rules, seed_patterns, validate_rules};
    use sace_model::{Snapshot, SymbolId};
    use std::collections::{BTreeMap, BTreeSet};

    fn linked(s: &Snapshot) -> BTreeMap<SymbolId, BTreeSet<SymbolId>> {
        let mut updates = BTreeMap::new();
        link_all(s, &mut updates);
        updates
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().map(|e| e.to).collect()))
            .collect()
    }

    #[test]
    fn sql_env_event_and_http_keys_link_consumers_to_providers() {
        let s = snap(
            vec![
                sym(
                    "sql_orders",
                    "sql",
                    "CREATE TABLE orders (id int);",
                    "table orders(id int)\nprovides sql:table:orders\nprovides sql:col:orders.id",
                ),
                sym(
                    "sql_orders_alter",
                    "sql",
                    "ALTER TABLE orders ADD total int;",
                    "alter orders\nprovides sql:table:orders",
                ),
                sym(
                    "rs_list",
                    "rust",
                    "fn list() {}",
                    "fn list()\nconsumes sql:table:orders",
                ),
                sym(
                    "py_report",
                    "python",
                    "def report(): ...",
                    "def report()\nconsumes sql:table:ORDERS",
                ),
                sym(
                    "ts_query",
                    "typescript",
                    "export async function q() { return db.query(`SELECT o.id FROM public.orders o JOIN customers c ON c.id = o.cid`); }",
                    "q",
                ),
                sym(
                    "env_example",
                    "config",
                    "STRIPE_KEY=sk_test\n",
                    "dotenv STRIPE_KEY: string\nprovides env:STRIPE_KEY",
                ),
                sym(
                    "ts_env",
                    "typescript",
                    "const k = process.env.STRIPE_KEY ?? '';",
                    "k",
                ),
                sym(
                    "ts_env_idx",
                    "typescript",
                    "const k = import.meta.env['STRIPE_KEY'];",
                    "k2",
                ),
                sym("py_env", "python", "x", "x\nconsumes env:STRIPE_KEY"),
                sym(
                    "ts_other_env",
                    "typescript",
                    "const k = process.env.UNKNOWN;",
                    "k3",
                ),
                sym(
                    "rs_route",
                    "rust",
                    "fn app() {}",
                    "fn app()\nprovides http:GET:/api/orders/:id",
                ),
                sym(
                    "ts_client",
                    "typescript",
                    "export const get = (id: string) => fetch(`/api/orders/${id}`);",
                    "get",
                ),
                sym(
                    "ts_express",
                    "typescript",
                    "app.post('/api/orders', create);",
                    "init",
                ),
                sym(
                    "ts_client_post",
                    "typescript",
                    "export const add = () => axios.post('/api/orders', {});",
                    "add",
                ),
                sym("py_pub", "python", "x", "x\nconsumes event:order.created"),
                sym(
                    "ts_sub",
                    "typescript",
                    "x",
                    "x\nprovides event:order.created",
                ),
            ],
            &[],
        );
        let l = linked(&s);
        let both_tables = ids(&["sql_orders", "sql_orders_alter"]);
        assert_eq!(l["rs_list"], both_tables);
        assert_eq!(l["py_report"], both_tables);
        assert_eq!(l["ts_query"], both_tables, "customers has no provider");
        assert_eq!(l["ts_env"], ids(&["env_example"]));
        assert_eq!(l["ts_env_idx"], ids(&["env_example"]));
        assert_eq!(l["py_env"], ids(&["env_example"]));
        assert!(!l.contains_key("ts_other_env"));
        assert_eq!(l["ts_client"], ids(&["rs_route"]));
        assert_eq!(l["ts_client_post"], ids(&["ts_express"]));
        assert_eq!(l["py_pub"], ids(&["ts_sub"]));
        assert!(!l.contains_key("sql_orders"), "providers carry no edges");

        // Incremental extraction agrees with the whole-snapshot pass for every consumer.
        for (sid, want) in &l {
            let got: BTreeSet<SymbolId> = consumer_edges(&s, &s.symbols[sid])
                .into_iter()
                .map(|e| e.to)
                .collect();
            assert_eq!(&got, want, "{sid}");
        }
        assert!(consumer_edges(&s, &s.symbols["sql_orders"]).is_empty());
    }

    #[test]
    fn repo_rules_link_a_custom_event_bus_across_languages() {
        let rules_toml = "# custom bus\n[[rule]]\nname = \"bus-pub\"\nlanguages = [\"typescript\"]\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"eventBus.publish(\"\n\n[[rule]]\nname = \"bus-sub\"\nlanguages = [\n  \"python\", # handlers\n]\nrole = \"provides\"\nkind = \"event\"\nprefixes = ['@bus.subscribe(']\nquote = true\n";
        let mut cfg = sym("cfg_rules", "config", rules_toml, "toml rule: array");
        cfg.container_id = "ctr_rules".into();
        let s = snap(
            vec![
                cfg,
                sym(
                    "ts_pub",
                    "typescript",
                    "export function checkout() { eventBus.publish(\"order.created\", o); }",
                    "checkout",
                ),
                sym(
                    "py_sub",
                    "python",
                    "@bus.subscribe(\"order.created\")\ndef on_created(e): ...",
                    "on_created",
                ),
                sym(
                    "py_other",
                    "python",
                    "@bus.subscribe('order.paid')\ndef on_paid(e): ...",
                    "on_paid",
                ),
            ],
            &[("cfg_rules", RULES_PATH)],
        );
        let rules = repo_rules(&s);
        assert_eq!(rules.len(), 2);
        assert!(
            rules
                .iter()
                .all(|r| r.origin.as_deref() == Some("cfg_rules"))
        );
        let l = linked(&s);
        // The publisher reaches the subscriber; every matched symbol also points at its rule.
        assert_eq!(l["ts_pub"], ids(&["py_sub", "cfg_rules"]));
        assert_eq!(l["py_sub"], ids(&["cfg_rules"]));
        assert_eq!(l["py_other"], ids(&["cfg_rules"]));
        assert_eq!(l.len(), 3);
        for sid in ["ts_pub", "py_sub", "py_other"] {
            let inc: BTreeSet<SymbolId> = consumer_edges(&s, &s.symbols[sid])
                .into_iter()
                .map(|e| e.to)
                .collect();
            assert_eq!(inc, l[sid], "{sid}");
        }
        assert!(validate_rules(&s, &ids(&["cfg_rules"])).is_empty());
    }

    #[test]
    fn malformed_rules_link_nothing() {
        let mut cfg = sym(
            "cfg",
            "config",
            "[[rule]]\nname = \"a\"\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"pub(\"\ncolor = 1\n",
            "t",
        );
        cfg.container_id = "ctr_rules".into();
        let s = snap(
            vec![cfg, sym("p", "typescript", "pub('t')", "p")],
            &[("cfg", RULES_PATH)],
        );
        assert!(repo_rules(&s).is_empty());
        assert!(linked(&s).is_empty());
    }

    #[test]
    fn seeds_cover_providers() {
        let ts = sym(
            "s",
            "typescript",
            "const k = process.env.STRIPE_KEY; db.query('SELECT 1 FROM orders');",
            "s",
        );
        let seeds = seed_patterns(&ts);
        for want in [
            "STRIPE_KEY=",
            "STRIPE_KEY:",
            "TABLE orders",
            "EXISTS ORDERS",
        ] {
            assert!(seeds.iter().any(|s| s == want), "{want}: {seeds:?}");
        }
        let md = sym("d", "markdown", "process.env.X", "d");
        assert!(seed_patterns(&md).is_empty());
        let py = sym("p", "python", "x", "x\nconsumes http:GET:/api/orders/<id>");
        assert!(seed_patterns(&py).iter().any(|s| s == "/orders/<"));
        assert!(seed_patterns(&sym("n", "typescript", "return 1;", "n")).is_empty());
    }
}
