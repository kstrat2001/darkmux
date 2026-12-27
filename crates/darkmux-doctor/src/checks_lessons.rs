//! Lessons left in a store that darkmux no longer reads: #3800.

use crate::{Check, Status};
use darkmux_crew::lessons_stranded::{stranded_stores, StrandedStore};

pub(crate) fn check_stranded_lessons() -> Check {
    stranded_status(&stranded_stores())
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
    let copies: Vec<String> = stores.iter().filter_map(StrandedStore::copy_command).collect();
    let copy = format!("copy them into this repository's store, from here:\nbash <<'COPY'\n{}\nCOPY", copies.join("\n"));
    let ends = stores.iter().map(StrandedStore::end_without_copying);
    (!copies.is_empty()).then_some(copy).into_iter().chain(ends).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_crew::lessons_stranded::StrandedLessons;

    /// Why: #3800.
    #[test]
    fn a_stranded_store_warns_with_its_path_and_the_command_that_copies_it() {
        assert_eq!(stranded_status(&[]).status, Status::Pass);
        let stores = [StrandedStore { path: "/w/it's/.darkmux/lessons.db".into(), found: StrandedLessons::Missing(3) }];
        let row = stranded_status(&stores);
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.contains("/w/it's/.darkmux/lessons.db holds 3 lesson(s)"), "{}", row.message);
        let hint = row.hint.unwrap();
        assert!(hint.contains(stores[0].copy_command().unwrap().as_str()) && hint.contains("import --as-new"), "{hint}");
        assert!(hint.ends_with("delete /w/it's/.darkmux/lessons.db"), "{hint}");

        let shown = crate::render_check_block(&stranded_status(&stores), 40);
        assert!(shown.contains(&stores[0].copy_command().unwrap()), "one line at any width, to paste: {shown:?}");

        let unreadable = StrandedStore { path: "/w/x".into(), found: StrandedLessons::Unreadable("why".into()) };
        assert_eq!(stranded_status(&[unreadable]).hint.unwrap(), "to end this notice without copying, delete /w/x");
    }
}
