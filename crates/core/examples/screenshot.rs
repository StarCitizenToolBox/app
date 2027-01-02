//! `screenshot <in.png> <out.jpg> <width> <height> <most bytes> <below>`: the
//! lower right part of a picture, without so much below it, as a JPEG as good as
//! fits. For `npm run shot` of the
//! plugins' repository.

use image::codecs::jpeg::JpegEncoder;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [from, to, width, height, most, below] = args.as_slice() else {
        return Err("screenshot <in.png> <out.jpg> <width> <height> <most bytes> <below>".into());
    };
    let (width, height, most): (u32, u32, usize) = (width.parse()?, height.parse()?, most.parse()?);
    let picture = image::open(from)?.to_rgb8();
    let (left, top) =
        (picture.width().checked_sub(width), picture.height().checked_sub(height + below.parse::<u32>()?));
    let (left, top) = left.zip(top).ok_or("the picture is too small")?;
    let picture = image::imageops::crop_imm(&picture, left, top, width, height).to_image();
    for quality in [94, 90, 85, 78, 70] {
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(&picture)?;
        if jpeg.len() <= most {
            return Ok(std::fs::write(to, jpeg)?);
        }
    }
    Err("too large even at a low quality".into())
}
