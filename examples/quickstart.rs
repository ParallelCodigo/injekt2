use injekt2::database::{PagedDatabase, Result, Value};

fn main() -> Result<()> {
    // A relative path puts the database in the directory you run from.
    let db = PagedDatabase::open("quickstart.inj4")?;
    let key = "note/1";

    // Read first so running the program again keeps your saved note.
    match db.get(key)? {
        None => {
            db.put(key, Value::Text("Buy limes".into()))?;
            println!("Saved a note. Run me again!");
        }
        Some(Value::Text(note)) => println!("Your note: {note}"),
        Some(Value::Binary(bytes)) => println!("Found {} bytes instead of text.", bytes.len()),
    }

    Ok(())
}
