// 测试用：读写 X11 剪贴板。用法：cliptool get | set-html TEXT HTML | set-image W H | set-files P...
use std::{env, thread, time::Duration};
fn main() {
    let a: Vec<String> = env::args().collect();
    let mut c = arboard::Clipboard::new().unwrap();
    match a[1].as_str() {
        "get" => {
            if let Ok(f) = c.get().file_list() { println!("files {:?}", f); }
            if let Ok(t) = c.get_text() { println!("text {t}"); }
            if let Ok(h) = c.get().html() { println!("html {h}"); }
            if let Ok(i) = c.get_image() { println!("image {}x{} {}", i.width, i.height, i.bytes.iter().map(|&b| b as u64).sum::<u64>()); }
        }
        "set-html" => { c.set_html(&a[3], Some(&a[2])).unwrap(); thread::sleep(Duration::from_secs(30)); }
        "set-image" => {
            let (w, h): (usize, usize) = (a[2].parse().unwrap(), a[3].parse().unwrap());
            let bytes: Vec<u8> = (0..w * h * 4).map(|i| if i % 4 == 3 { 255 } else { (i * 7 % 256) as u8 }).collect();
            c.set_image(arboard::ImageData { width: w, height: h, bytes: bytes.into() }).unwrap();
            thread::sleep(Duration::from_secs(30));
        }
        "set-files" => { c.set().file_list(&a[2..]).unwrap(); thread::sleep(Duration::from_secs(30)); }
        _ => {}
    }
}
