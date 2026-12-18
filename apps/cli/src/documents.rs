use std::path::Path;
use std::sync::atomic::AtomicBool;

use fastfind_app::{config::Config, paths};
use fastfind_content::documents::{self, Criteria, Format, Library};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn run(args: &[String]) -> i32 {
    if args.is_empty() || args == ["--help"] {
        println!(
            "fastfind documents [--db DIR] <command>

  add DIR                 opt in to indexing a folder
  remove DIR              remove a folder from document search
  folders                 list selected folders
  refresh                 reconcile selected folders
  status                  show index coverage
  search QUERY            search document text
  save QUERY              save a search and start tracking changes
  rules                   list saved searches
  changes ID              show newly matching files
  review ID GENERATION    mark a displayed generation reviewed
  forget ID               delete a saved search
  clear-cache             clear cached document text

search/save accept --folder DIR and --format pdf|docx.
search/changes accept --limit N and --preview."
        );
        return 0;
    }
    match execute(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("documents: {error}");
            1
        }
    }
}

fn execute(args: &[String]) -> Result<()> {
    let mut db = paths::default_db();
    let mut format = None;
    let mut folder = None;
    let mut limit = 20;
    let mut preview = false;
    let mut positional = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--db" => db = args.next().ok_or("Missing database path")?.into(),
            "--folder" => {
                folder = Some(Path::new(args.next().ok_or("Missing folder")?).canonicalize()?)
            }
            "--format" => {
                format = Some(match args.next() {
                    Some("pdf") => Format::Pdf,
                    Some("docx") => Format::Docx,
                    _ => return Err("Expected --format pdf or docx".into()),
                });
            }
            "--limit" => limit = args.next().ok_or("Missing result limit")?.parse()?,
            "--preview" => preview = true,
            "--" => {
                positional.extend(args);
                break;
            }
            word if word.starts_with("--") => return Err(format!("Unknown flag {word}").into()),
            word => positional.push(word),
        }
    }
    let library = Library::new(&db, Config::load(&db).excludes(paths::home().as_deref()));
    match positional.as_slice() {
        ["add", path] => library.add_folder(Path::new(path))?,
        ["remove", path] => {
            let path = Path::new(path);
            library.remove_folder(&path.canonicalize().unwrap_or_else(|_| path.to_owned()))?;
            library.refresh(&std::env::current_exe()?, false, &AtomicBool::new(false))?;
        }
        ["folders"] => print_json(&library.folders()?)?,
        ["refresh"] => {
            library.resume()?;
            library.refresh(&std::env::current_exe()?, true, &AtomicBool::new(false))?;
        }
        ["status"] => print_json(&library.coverage()?)?,
        ["clear-cache"] => library.clear_cache()?,
        ["save", query] => library.save_rule(Criteria {
            filters: Vec::new(),
            query: query.to_string(),
            folder,
            format,
        })?,
        ["rules"] => print_json(&library.rules()?)?,
        ["review", id, generation] => library.mark_reviewed(id.parse()?, generation.parse()?)?,
        ["forget", id] => library.delete_rule(id.parse()?)?,
        ["search", query] => {
            let criteria = Criteria {
                filters: Vec::new(),
                query: query.to_string(),
                folder,
                format,
            };
            let page = filtered_search(&library, &criteria, None, false, limit)?;
            show_page(&library, page, &criteria.query, preview)?;
        }
        ["changes", id] => {
            let id: i64 = id.parse()?;
            let rule = library
                .rules()?
                .into_iter()
                .find(|rule| rule.id == id)
                .ok_or("Saved search not found")?;
            let page = filtered_search(&library, &rule.criteria, Some(rule.reviewed), true, limit)?;
            show_page(&library, page, &rule.criteria.query, preview)?;
        }
        _ => return Err("Invalid command. See fastfind documents --help".into()),
    }
    Ok(())
}

fn filtered_search(
    library: &Library,
    criteria: &Criteria,
    reviewed: Option<u64>,
    only_new: bool,
    limit: usize,
) -> Result<documents::SearchPage> {
    let filters = criteria
        .filters
        .iter()
        .map(|filter| {
            fastfind_app::SearchFilter::parse(filter, fastfind_core::model::now_unix())
                .ok_or_else(|| format!("Invalid saved filter {filter}"))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    library.search_filtered(
        criteria,
        reviewed,
        only_new,
        limit.clamp(1, 1_000),
        |path| fastfind_app::content_search::matches_filters(path, &filters),
    )
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn show_page(
    library: &Library,
    page: documents::SearchPage,
    query: &str,
    preview: bool,
) -> Result<()> {
    if !preview {
        return print_json(&page);
    }
    // Preview the first result separately, as the desktop does on selection.
    let selected = match page.hits.first() {
        Some(hit) => library.preview(hit, query)?,
        None => None,
    };
    print_json(&serde_json::json!({ "page": page, "preview": selected }))
}

pub fn extract(args: &[String]) -> i32 {
    let [path] = args else { return 2 };
    #[cfg(unix)]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    match print_json(&documents::extract(Path::new(path))) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}
