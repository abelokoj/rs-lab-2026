#![no_main]

use libfuzzer_sys::fuzz_target;
use rupdf_color::{ColorParams, ColorSpace, Converter, IccProfile};

fuzz_target!(|data: &[u8]| {
    if let Ok(profile) = IccProfile::parse(data) {
        let _ = profile.description();
        let _ = profile.version();
        let _ = profile.space();
        let _ = profile.id();
        let components = profile.components();
        if (1..=16).contains(&components)
            && let Ok(space) = ColorSpace::from_icc(data, components)
        {
            if let Ok(to_rgb) =
                Converter::new(&space, &ColorSpace::device_rgb(), ColorParams::default())
            {
                let src = vec![0.5_f32; components];
                let mut dst = [0.0_f32; 3];
                to_rgb.convert(&src, &mut dst);
            }
            if let Ok(from_rgb) =
                Converter::new(&ColorSpace::device_rgb(), &space, ColorParams::default())
            {
                let mut dst = vec![0.0_f32; components];
                from_rgb.convert(&[0.25, 0.5, 0.75], &mut dst);
            }
        }
    }
});
