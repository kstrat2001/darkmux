//! Lessons left in a store that darkmux no longer reads: #3800.

use crate::{Check, Status};
use darkmux_crew::lessons_stranded::{stranded_stores, StrandedStore};

pub(crate) fn check_stranded_lessons() -> Check {
    stranded_stores().map_or_else(|e| unreadable_status(&e), |stores| stranded_status(&stores))
}

fn unreadable_status(e: &anyhow::Error) -> Check {
    let message = format!("this repository's lessons could not be read, so older stores were not compared with them: {e:#}");
    Check { name: "repo lessons".to_string(), status: Status::Warn, message, hint: None }
}

fn stranded_status(stores: &[StrandedStore]) -> Check {
    let name = "repo lessons".to_string();
    if stores.is_empty() {
        return Check { name, status: Status::Pass, message: "none left in a store darkmux no longer reads".into(), hint: None };
    }
    Check {
        name,
        status: Status::Warn,
        message: stores.iter().map(StrandedStore::describe).collect::<Vec<_>>().join("; "),
        hint: Some(remedy(stores)),
    }
}

fn remedy(stores: &[StrandedStore]) -> String {
    let caution = stores.iter().find_map(StrandedStore::caution).map(str::to_string);
    let copies: Vec<String> = stores.iter().filter_map(StrandedStore::copy_command).collect();
    let copy = (!copies.is_empty()).then(|| {
        format!("copy into this repository's store what it does not hold, from here:\nbash <<'COPY'\n{}\nCOPY", copies.join("\n"))
    });
    caution.into_iter().chain(copy).chain(stores.iter().map(StrandedStore::otherwise)).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_crew::lessons_stranded::{Cause, StrandedLessons};

    /// Why: #3800.
    #[test]
    fn a_stranded_store_warns_with_its_path_and_the_command_that_copies_it() {
        assert_eq!(stranded_status(&[]).status, Status::Pass);
        let found = StrandedLessons::Unsettled { absent: vec!["gone".into()], differs: vec!["mine".into()] };
        let stores = [StrandedStore { path: "/w/it's/.darkmux/lessons.db".into(), found }];
        let copy = stores[0].copy_command().unwrap();
        let row = stranded_status(&stores);
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.contains("/w/it's/.darkmux/lessons.db holds lessons darkmux no longer reads"), "{}", row.message);
        assert!(row.message.contains("\"gone\"; 1 differs from yours: \"mine\""), "{}", row.message);
        let hint = row.hint.unwrap();
        assert!(copy.contains("import --as-new"), "{copy}");
        assert!(hint.find("you may have removed").unwrap() < hint.find(copy.as_str()).unwrap(), "{hint}");
        assert!(hint.ends_with("rename or delete /w/it's/.darkmux/lessons.db"), "{hint}");

        let shown = crate::render_check_block(&stranded_status(&stores), 40);
        assert!(shown.contains(&copy), "one line at any width, to paste: {shown:?}");
    }

    /// Why: #3801.
    #[test]
    fn a_store_that_was_not_read_has_a_remedy_and_no_command() {
        let found = StrandedLessons::Unreadable { why: "why".into(), cause: Cause::Newer };
        let row = stranded_status(&[StrandedStore { path: "/w/x".into(), found }]);
        assert_eq!(row.hint.unwrap(), "to see what it holds, upgrade darkmux");
        let row = unreadable_status(&anyhow::anyhow!("locked"));
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.ends_with("were not compared with them: locked"), "{}", row.message);
    }
}
