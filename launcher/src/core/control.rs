use super::picker::{self, Check, Outcome, Target};
use std::path::PathBuf;

pub const FINALISTS: usize = 3;
pub const AFTER: &str = "Без обхода, повтор в конце";
pub const IDLE: &str = "Движок без изменения пакетов";
const SPOILED: usize = 3;

#[derive(Clone, Debug)]
pub struct Repeat {
    pub path: PathBuf,
    pub name: String,
    pub error: Option<String>,
    pub checks: Vec<Check>,
}

#[derive(Clone, Debug, Default)]
pub struct Control {
    pub after: Vec<Check>,
    pub idle: Option<Result<Vec<Check>, String>>,
    pub repeats: Vec<Repeat>,
}

pub fn opened(base: &Check, now: &Check) -> bool {
    !base.ok && !base.skipped && !base.unproven() && now.ok && !now.skipped
}

pub fn closed(base: &Check, now: &Check) -> bool {
    base.ok && !base.skipped && !now.ok && !now.skipped && !now.unproven()
}

pub fn changed(base: &[Check], now: &[Check]) -> Vec<usize> {
    (0..base.len().min(now.len())).filter(|&i| opened(&base[i], &now[i]) || closed(&base[i], &now[i])).collect()
}

pub fn finalists(targets: &[Target], results: &[Outcome]) -> Vec<usize> {
    let mask = picker::mask(targets, results, None);
    let base = results.iter().find(|o| o.path.is_none()).map(|o| o.clean_score(&mask)).unwrap_or(0);
    let mut idx: Vec<usize> = (0..results.len())
        .filter(|&i| results[i].path.is_some() && results[i].error.is_none() && results[i].checks.len() == targets.len())
        .filter(|&i| results[i].clean_score(&mask) > base)
        .collect();
    idx.sort_by_key(|&i| (std::cmp::Reverse(results[i].clean_score(&mask)), results[i].frozen(), i));
    idx.truncate(FINALISTS);
    idx.sort_by_key(|&i| std::cmp::Reverse(i));
    idx
}

impl Control {
    fn pairs<'a>(&'a self, base: &'a [Check]) -> impl Iterator<Item = (&'a Check, &'a Check)> {
        let same = self.after.len() == base.len();
        base.iter().zip(&self.after).filter(move |_| same)
    }

    pub fn mask(&self, base: &[Check]) -> Vec<bool> {
        if self.after.len() != base.len() {
            return vec![false; base.len()];
        }
        self.pairs(base).map(|(b, a)| opened(b, a) || closed(b, a)).collect()
    }

    pub fn spoiled(&self, base: &[Check]) -> bool {
        let worked = base.iter().filter(|c| c.ok && !c.skipped).count();
        let lost = self.pairs(base).filter(|(b, a)| closed(b, a)).count();
        lost >= SPOILED && lost * 10 >= worked
    }

    fn named(targets: &[Target], base: &[Check], now: &[Check], f: fn(&Check, &Check) -> bool) -> Vec<String> {
        if now.len() != base.len() {
            return Vec::new();
        }
        targets.iter().zip(base.iter().zip(now)).filter(|(_, (b, n))| f(b, n)).map(|(t, _)| picker::check_label(t)).collect()
    }

    pub fn opened(&self, targets: &[Target], base: &[Check]) -> Vec<String> {
        Self::named(targets, base, &self.after, opened)
    }

    pub fn closed(&self, targets: &[Target], base: &[Check]) -> Vec<String> {
        Self::named(targets, base, &self.after, closed)
    }

    pub fn report_lines(&self, targets: &[Target], results: &[Outcome]) -> Vec<String> {
        let Some(base) = results.iter().find(|o| o.path.is_none()) else { return Vec::new() };
        let passed = |c: &[Check]| c.iter().filter(|c| c.ok && !c.skipped).count();
        let list = |v: Vec<String>| if v.is_empty() { "нет".to_string() } else { v.join(", ") };
        let mut out = Vec::new();
        if self.after.len() == base.checks.len() {
            out.push(format!("{AFTER}: прошло {}, в начале {} (проверок {})", passed(&self.after), passed(&base.checks), targets.len()));
            out.push(format!("Открылись без обхода к концу, в счёт не идут: {}", list(self.opened(targets, &base.checks))));
            out.push(format!("Открывались без обхода в начале и перестали, в счёт не идут: {}", list(self.closed(targets, &base.checks))));
            if self.spoiled(&base.checks) {
                out.push("РЕЗУЛЬТАТ НЕНАДЁЖЕН: за время подбора без обхода перестало открываться слишком много. Подбор лучше повторить позже".into());
            }
        }
        match &self.idle {
            Some(Ok(c)) if c.len() == base.checks.len() => {
                out.push(format!("{IDLE} (без починки DNS): прошло {}", passed(c)));
                out.push(format!("Открылись только с ним: {}", list(Self::named(targets, &base.checks, c, opened))));
                out.push(format!("Перестали открываться с ним: {}", list(Self::named(targets, &base.checks, c, closed))));
            }
            Some(Err(e)) => out.push(format!("{IDLE}: не запустился, {e}")),
            _ => {}
        }
        if !self.repeats.is_empty() {
            out.push("Лучшие ещё раз, в обратном порядке с паузами (на выбор лучшего не влияет):".into());
        }
        let mask = picker::mask(targets, results, Some(self));
        for r in &self.repeats {
            if let Some(e) = &r.error {
                out.push(format!("  {}: не запустилась, {e}", r.name));
                continue;
            }
            let Some(first) = results.iter().find(|o| o.path.as_ref() == Some(&r.path) && o.checks.len() == r.checks.len()) else { continue };
            let again = Outcome { checks: r.checks.clone(), ..first.clone() };
            let differs = |was: bool| -> Vec<String> {
                let keep = |i: usize| !mask.get(i).copied().unwrap_or(false) && first.checks[i].counted() && r.checks[i].counted();
                (0..r.checks.len()).filter(|&i| keep(i) && first.checks[i].ok == was && r.checks[i].ok != was).map(|i| picker::check_label(&targets[i])).collect()
            };
            out.push(format!(
                "  {}: {} → {}; не подтвердились: {}; прошли только со второго раза: {}",
                r.name,
                first.clean_score(&mask),
                again.clean_score(&mask),
                list(differs(true)),
                list(differs(false))
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::picker::CheckKind;
    use crate::core::volume::Volume;

    fn c(ok: bool) -> Check {
        Check { ok, code: if ok { 200 } else { 0 }, exit: if ok { 0 } else { 28 }, ms: 10, ..Check::failed() }
    }

    fn targets(n: usize) -> Vec<Target> {
        (0..n).map(|i| Target { name: format!("s{i}"), category: "x".into(), url: format!("https://s{i}/"), kind: CheckKind::Tls13 }).collect()
    }

    fn out(path: Option<&str>, ok: &[bool]) -> Outcome {
        Outcome { name: path.unwrap_or("Без обхода").into(), path: path.map(PathBuf::from), error: None, checks: ok.iter().map(|o| c(*o)).collect(), ray: None }
    }

    #[test]
    fn site_open_without_bypass_at_the_end_is_not_a_win() {
        let t = targets(4);
        let results = vec![out(None, &[false, false, true, true]), out(Some("a"), &[true, false, true, true]), out(Some("b"), &[false, true, true, true])];
        let control = Control { after: vec![c(true), c(false), c(true), c(true)], ..Default::default() };
        let mask = picker::mask(&t, &results, Some(&control));
        assert_eq!(mask, vec![true, false, false, false]);
        assert_eq!((results[1].clean_score(&mask), results[2].clean_score(&mask)), (2, 3));
        assert!(!control.spoiled(&results[0].checks));
        assert!(matches!(picker::choose(&t, &results, None, Some(&control)), picker::Choice::Switch { name, score: 3, .. } if name == "b"));
        let none = Control::default();
        assert_eq!(picker::mask(&t, &results, Some(&none)), picker::mask(&t, &results, None), "без повтора в конце ничего не меняется");
    }

    #[test]
    fn run_is_unreliable_only_when_many_sites_were_lost() {
        let t = targets(20);
        let base = out(None, &[true; 20]);
        let after = |lost: usize| Control { after: (0..20).map(|i| c(i >= lost)).collect(), ..Default::default() };
        assert!(!after(0).spoiled(&base.checks) && !after(2).spoiled(&base.checks));
        assert!(after(3).spoiled(&base.checks));
        let many = out(None, &[true; 48]);
        let part = |lost: usize| Control { after: (0..48).map(|i| c(i >= lost)).collect(), ..Default::default() };
        assert!(!part(4).spoiled(&many.checks) && part(5).spoiled(&many.checks));
        let good = out(Some("a"), &[true; 20]);
        assert_eq!(picker::choose(&t, &[base, good], None, Some(&after(3))), picker::Choice::Unstable);
    }

    #[test]
    fn unproven_and_skipped_checks_do_not_count_as_changes() {
        let soft = Check { volume: Volume::Short(355), code: 404, ..c(false) };
        assert!(!opened(&soft, &c(true)) && !closed(&c(true), &soft));
        let skipped = Check::skipped_from(&c(false));
        assert!(!opened(&skipped, &c(true)) && !closed(&c(true), &skipped));
        assert_eq!(changed(&[c(true), c(false), c(true)], &[c(false), c(true), c(true)]), vec![0, 1]);
    }

    #[test]
    fn best_three_are_repeated_backwards() {
        let t = targets(4);
        let results = vec![
            out(None, &[true, false, false, false]),
            out(Some("a"), &[true, true, true, true]),
            out(Some("b"), &[true, true, false, false]),
            out(Some("c"), &[true, true, true, false]),
            out(Some("d"), &[true, true, true, true]),
            out(Some("e"), &[true, false, false, false]),
        ];
        let names: Vec<&str> = finalists(&t, &results).into_iter().map(|i| results[i].name.as_str()).collect();
        assert_eq!(names, ["d", "c", "a"]);
        assert!(finalists(&t, &[out(None, &[true; 4]), out(Some("a"), &[true; 4])]).is_empty(), "без блокировок сравнивать нечего");
    }

    #[test]
    fn report_explains_every_control() {
        let t = targets(3);
        let results = vec![out(None, &[false, false, true]), out(Some("a"), &[true, true, true])];
        let control = Control {
            after: vec![c(true), c(false), c(true)],
            idle: Some(Ok(vec![c(false), c(true), c(false)])),
            repeats: vec![
                Repeat { path: "a".into(), name: "A".into(), error: None, checks: vec![c(false), c(false), c(true)] },
                Repeat { path: "z".into(), name: "Z".into(), error: Some("нет файла".into()), checks: vec![] },
            ],
        };
        let text = control.report_lines(&t, &results).join("\n");
        for part in [
            "прошло 2, в начале 1 (проверок 3)",
            "Открылись без обхода к концу, в счёт не идут: x / s0 (TLS 1.3)",
            "и перестали, в счёт не идут: нет",
            "прошло 1\nОткрылись только с ним: x / s1 (TLS 1.3)\nПерестали открываться с ним: x / s2 (TLS 1.3)",
            "  A: 2 → 1; не подтвердились: x / s1 (TLS 1.3); прошли только со второго раза: нет",
            "  Z: не запустилась, нет файла",
        ] {
            assert!(text.contains(part), "{part}\n---\n{text}");
        }
        assert!(!text.contains("НЕНАДЁЖЕН"));
        assert!(Control::default().report_lines(&t, &results).is_empty());
    }
}
