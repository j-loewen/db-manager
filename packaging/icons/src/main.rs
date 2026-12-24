//! Renders `crates/app/ui/app-icon.svg` into `crates/app/app-icon.ico`
//! and the PNG for Linux.

use resvg::{tiny_skia, usvg};
use std::fs;
use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let svg = fs::read(root.join("crates/app/ui/app-icon.svg")).expect("read app-icon.svg");
    let tree = usvg::Tree::from_data(&svg, &usvg::Options::default(), &usvg::Resolvers::default())
        .expect("parse app-icon.svg");
    // One image per size Windows asks for.
    let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16, 20, 24, 32, 40, 48, 64, 128, 256] {
        let mut pixmap = tiny_skia::Pixmap::new(size, size).expect("a size above zero");
        let scale = size as f32 / tree.size().width();
        resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
        let image = ico::IconImage::from_rgba_data(size, size, pixmap.take_demultiplied());
        dir.add_entry(ico::IconDirEntry::encode(&image).expect("encode icon"));
    }
    let path = root.join("crates/app/app-icon.ico");
    dir.write(fs::File::create(&path).expect("create app-icon.ico")).expect("write app-icon.ico");
    println!("wrote {}", path.display());

    let mut pixmap = tiny_skia::Pixmap::new(256, 256).expect("a size above zero");
    let scale = 256.0 / tree.size().width();
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let path = root.join("packaging/linux/io.github.j_loewen.DbManager.png");
    pixmap.save_png(&path).expect("write the PNG");
    println!("wrote {}", path.display());
}
