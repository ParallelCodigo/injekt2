# Five-minute quick start

Build a tiny notebook that remembers a note after the program exits. You'll
use `PagedDatabase`, which stores data in a local file. No server is required.

A **key** is the name you look up, like `"note/1"`. A **value** is what you save
under that name, like `"Buy limes"`. The slash is just part of the key.

## 1. Start a project (1 minute)

Use [Rust and Cargo](https://www.rust-lang.org/tools/install) 1.89 or newer.
Run `rustc --version` to check. In a terminal, run these commands in order.

```sh
cargo new tiny_notes
cd tiny_notes
cargo add injekt2@2.1.0
```

Already in the injekt2 repository? Run `cargo run --example quickstart`
twice from the repository root, then skip to the explanation in step 3.
The [example source](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/examples/quickstart.rs)
is the same program.

## 2. Save your first note (2 minutes)

Replace **all** of `src/main.rs` in `tiny_notes` with this code and save it.

```rust,no_run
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
```

## 3. Run it twice (1 minute)

From the `tiny_notes` directory, run `cargo run --quiet`. On the first run
you should see

```text
Saved a note. Run me again!
```

Run `cargo run --quiet` again. The first process has exited, so this time
the note comes from disk.

```text
Your note: Buy limes
```

- `open` creates the file if it's missing. The next run opens that same file.
- `?` passes an error back to `main`'s caller. If the read succeeds, `match`
  handles the result. `None` means the key is absent. `Some` contains a value.
- `Value::Text` holds a Rust `String`. The `.into()` converts the quoted text
  to that owned string. `Value::Binary` holds raw bytes, such as an image.
- `put` saves a value immediately. The program calls it only when the key is
  missing. `Ok(())` tells Rust the program finished successfully.

## 4. Change it and check your work (1 minute)

Insert `db.put(key, Value::Text("Buy coffee".into()))?;` on a new line
just **above** `match` and run the program once.

Remove the line and run again. You should still see `Your note: Buy coffee`.
Writing the same key replaces its value. To start over, put `db.remove(key)?;`
above `match` for one run. The missing-key branch will save the original note
again. Remove the extra line afterward.

## If the output surprises you

- **Already seeing a note?** You ran the program in a folder that already
  contains `quickstart.inj4`. Change the filename in `open` for a fresh demo.
- **A second file appeared.** `quickstart.inj4.injekt-lock` coordinates access
  between processes. Leave it in place. Keep both files in a writable local folder.
- **The note disappeared.** Check the terminal's working directory. A relative
  path in a different directory points to a different file.

Next, try another key such as `"note/2"` and read both with `db.prefix("note/")?`.
See the [INJ4 guide](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/PAGED.md)
for ordered reads, batches and advice on choosing a storage format.

## Follow the note through the source

To see how one write works, open these files in order and search for the
function names. You can skip the file format details on a first read.

1. [`put` and `batch`](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/src/database/paged/mod.rs)
   turn the note into an edit and check its size.
2. [`modify` and `change`](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/src/database/paged/tree.rs)
   find the sorted block of keys where the note belongs. That block is a leaf.
3. [`commit`](https://github.com/ParallelCodigo/injekt2/blob/v2.1.0/src/database/paged/pages.rs)
   writes the changed blocks, then saves the starting point for future reads.
   That's how the next run finds the note.
