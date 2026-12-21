//! Fixture tests for ES private methods, constructors, and accessors in JS/TS/TSX.

#[cfg(test)]
mod tests {
    use crate::analysis::parser::parse_bytes;
    use crate::core::types::FuncInfo;

    const HUB_TS: &str = r#"class Hub {
  constructor(seed: number, label: string) {
    this.seed = seed;
    this.label = label;
  }

  run(a: number): number {
    if (a > 1 && a < 10) {
      return a;
    }
    return 0;
  }

  #propose(a: number, b: number): number {
    const first = [a, b].map((x) => {
      if (x > 1) {
        return x;
      }
      return 0;
    });
    const second = first.map((x) => {
      if (x < 0) {
        return -x;
      }
      return x;
    });
    return second[0] + second[1];
  }

  static #make(value: number): Hub {
    if (value < 0) {
      return new Hub(0, '');
    }
    return new Hub(value, '');
  }

  #shadow(a: number): number {
    return a + 1;
  }

  shadow(a: number): number {
    return a + 2;
  }

  get size(): number {
    return this.#shadow(1);
  }

  set size(v: number) {
    this.#shadow(v);
  }

  get #hidden(): number {
    return 2;
  }

  set #hidden(v: number) {
    this.#shadow(v);
  }
}
"#;

    const HUB_JS: &str = r#"class Hub {
  constructor(seed, label) {
    this.seed = seed;
    this.label = label;
  }

  run(a) {
    if (a > 1 && a < 10) {
      return a;
    }
    return 0;
  }

  #propose(a, b) {
    const first = [a, b].map((x) => {
      if (x > 1) {
        return x;
      }
      return 0;
    });
    const second = first.map((x) => {
      if (x < 0) {
        return -x;
      }
      return x;
    });
    return second[0] + second[1];
  }

  static #make(value) {
    if (value < 0) {
      return new Hub(0, '');
    }
    return new Hub(value, '');
  }

  #shadow(a) {
    return a + 1;
  }

  shadow(a) {
    return a + 2;
  }

  get size() {
    return this.#shadow(1);
  }

  set size(v) {
    this.#shadow(v);
  }

  get #hidden() {
    return 2;
  }

  set #hidden(v) {
    this.#shadow(v);
  }
}
"#;

    const HUB_TSX: &str = r#"class Hub {
  constructor(seed: number, label: string) {
    this.seed = seed;
    this.label = label;
  }

  run(a: number): number {
    if (a > 1 && a < 10) {
      return a;
    }
    return 0;
  }

  #propose(a: number, b: number): number {
    const first = [a, b].map((x) => {
      if (x > 1) {
        return x;
      }
      return 0;
    });
    const second = first.map((x) => {
      if (x < 0) {
        return -x;
      }
      return x;
    });
    return second[0] + second[1];
  }

  static #make(value: number): Hub {
    if (value < 0) {
      return new Hub(0, '');
    }
    return new Hub(value, '');
  }

  #shadow(a: number): number {
    return a + 1;
  }

  shadow(a: number): number {
    return a + 2;
  }

  get size(): number {
    return this.#shadow(1);
  }

  set size(v: number) {
    this.#shadow(v);
  }

  get #hidden(): number {
    return 2;
  }

  set #hidden(v: number) {
    this.#shadow(v);
  }

  render() {
    return <div>{this.#shadow(1)}</div>;
  }
}
"#;

    fn by_qn<'a>(fns: &'a [FuncInfo], qn: &str) -> Vec<&'a FuncInfo> {
        fns.iter().filter(|f| f.qn.as_deref() == Some(qn)).collect()
    }

    fn assert_metrics(
        f: &FuncInfo,
        name: &str,
        cc: u32,
        cog: u32,
        ln: u32,
        pc: u32,
    ) {
        assert_eq!(f.n, name, "name mismatch: {f:?}");
        assert_eq!(f.cc, Some(cc), "cc mismatch for {}: {f:?}", f.n);
        assert_eq!(f.cog, Some(cog), "cog mismatch for {}: {f:?}", f.n);
        assert_eq!(f.ln, ln, "ln mismatch for {}: {f:?}", f.n);
        assert_eq!(f.pc, Some(pc), "pc mismatch for {}: {f:?}", f.n);
    }

    fn assert_fixture(lang: &str, source: &str, extra_render: bool) {
        let sa = parse_bytes(source.as_bytes(), lang)
            .unwrap_or_else(|| panic!("{lang} parse failed"));
        let fns = sa.functions.as_ref().expect("no functions");

        let constructor = by_qn(fns, "Hub::constructor");
        assert_eq!(constructor.len(), 1, "{lang}: {fns:?}");
        assert_metrics(constructor[0], "constructor", 1, 0, 4, 2);
        assert!(constructor[0].is_method, "{lang}: constructor must be a method");
        assert!(!constructor[0].is_anonymous);

        let run = by_qn(fns, "Hub::run");
        assert_eq!(run.len(), 1, "{lang}: {fns:?}");
        assert_metrics(run[0], "run", 3, 2, 6, 1);

        let propose = by_qn(fns, "Hub::#propose");
        assert_eq!(propose.len(), 1, "{lang}: {fns:?}");
        assert_metrics(propose[0], "#propose", 1, 0, 7, 2);

        let make = by_qn(fns, "Hub::#make");
        assert_eq!(make.len(), 1, "{lang}: {fns:?}");
        assert_metrics(make[0], "#make", 2, 1, 6, 1);

        // `#shadow` and public `shadow` in the same class stay distinct.
        let private_shadow = by_qn(fns, "Hub::#shadow");
        assert_eq!(private_shadow.len(), 1, "{lang}: {fns:?}");
        assert_metrics(private_shadow[0], "#shadow", 1, 0, 3, 1);
        let public_shadow = by_qn(fns, "Hub::shadow");
        assert_eq!(public_shadow.len(), 1, "{lang}: {fns:?}");
        assert_metrics(public_shadow[0], "shadow", 1, 0, 3, 1);

        // Public getter/setter share `Hub::size`; distinguish them by parameter count.
        let size = by_qn(fns, "Hub::size");
        assert_eq!(size.len(), 2, "{lang}: {fns:?}");
        assert!(size.iter().any(|f| f.pc == Some(0)), "{lang}: getter missing: {size:?}");
        assert!(size.iter().any(|f| f.pc == Some(1)), "{lang}: setter missing: {size:?}");
        for f in size {
            assert_eq!(f.n, "size");
            assert_eq!(f.cc, Some(1));
            assert_eq!(f.cog, Some(0));
            assert_eq!(f.ln, 3);
        }

        // Private getter/setter share `Hub::#hidden`.
        let hidden = by_qn(fns, "Hub::#hidden");
        assert_eq!(hidden.len(), 2, "{lang}: {fns:?}");
        assert!(hidden.iter().any(|f| f.pc == Some(0)), "{lang}: private getter missing: {hidden:?}");
        assert!(hidden.iter().any(|f| f.pc == Some(1)), "{lang}: private setter missing: {hidden:?}");
        for f in hidden {
            assert_eq!(f.n, "#hidden");
            assert_eq!(f.cc, Some(1));
            assert_eq!(f.cog, Some(0));
            assert_eq!(f.ln, 3);
        }

        // Lambdas inside `#propose` nest under its private qualified path.
        let first_map = fns
            .iter()
            .find(|f| f.n == "Hub::#propose > map")
            .unwrap_or_else(|| panic!("{lang}: first nested lambda missing: {fns:?}"));
        assert_metrics(first_map, "Hub::#propose > map", 2, 1, 6, 1);
        assert!(first_map.is_anonymous);

        let second_map = fns
            .iter()
            .find(|f| f.n == "Hub::#propose > map#2")
            .unwrap_or_else(|| panic!("{lang}: second nested lambda missing: {fns:?}"));
        assert_metrics(second_map, "Hub::#propose > map#2", 2, 1, 6, 1);
        assert!(second_map.is_anonymous);

        let render = by_qn(fns, "Hub::render");
        if extra_render {
            assert_eq!(render.len(), 1, "{lang}: {fns:?}");
            assert_metrics(render[0], "render", 1, 0, 3, 0);
        } else {
            assert!(render.is_empty(), "{lang}: unexpected render: {render:?}");
        }

        let expected_count = if extra_render { 13 } else { 12 };
        assert_eq!(fns.len(), expected_count, "{lang}: {fns:?}");
    }

    #[test]
    fn typescript_private_methods_constructors_and_accessors_are_measured() {
        assert_fixture("typescript", HUB_TS, false);
    }

    #[test]
    fn javascript_private_methods_constructors_and_accessors_are_measured() {
        assert_fixture("javascript", HUB_JS, false);
    }

    #[test]
    fn tsx_private_methods_constructors_and_accessors_are_measured() {
        assert_fixture("tsx", HUB_TSX, true);
    }
}
