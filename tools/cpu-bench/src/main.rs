use std::time::Instant;
use vello_cpu::color::palette::css;
use vello_cpu::kurbo::{Affine, Circle, Rect, Shape};
use vello_cpu::{Pixmap, RenderContext, Resources};

const W: u16 = 1600;
const H: u16 = 900;

fn bench(name: &str, iters: u32, mut draw: impl FnMut(&mut RenderContext)) {
    let mut ctx = RenderContext::new(W, H);
    let mut res = Resources::new();
    let mut pix = Pixmap::new(W, H);
    // 预热
    for _ in 0..3 {
        draw(&mut ctx);
        ctx.flush();
        ctx.render(&mut pix, &mut res);
    }
    let mut samples = Vec::with_capacity(iters as usize);
    for _ in 0..iters {
        let t = Instant::now();
        draw(&mut ctx);
        ctx.flush();
        ctx.render(&mut pix, &mut res);
        samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = samples[samples.len() / 2];
    let p95 = samples[(samples.len() as f64 * 0.95) as usize % samples.len()];
    let avg: f64 = samples.iter().sum::<f64>() / samples.len() as f64;
    println!("{:<28} avg {:6.2}ms  p50 {:6.2}ms  p95 {:6.2}ms", name, avg, p50, p95);
}

fn main() {
    println!("vello_cpu bench {}x{} (threads={})", W, H, std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1));

    bench("clear 全屏", 20, |ctx| {
        ctx.reset();
        ctx.set_paint(css::BLACK);
        ctx.fill_rect(&Rect::new(0.0, 0.0, W as f64, H as f64));
    });

    bench("400 个 AA 圆", 20, |ctx| {
        ctx.reset();
        ctx.set_paint(css::WHITE);
        ctx.fill_rect(&Rect::new(0.0, 0.0, W as f64, H as f64));
        for i in 0..400 {
            let x = ((i * 37) % W as usize) as f64;
            let y = ((i * 53) % H as usize) as f64;
            ctx.set_paint(css::ROYAL_BLUE.with_alpha(0.6));
            ctx.fill_path(&Circle::new((x, y), 24.0).to_path(0.1));
        }
    });

    bench("400 个圆角矩形(带缩放)", 20, |ctx| {
        ctx.reset();
        ctx.set_paint(css::WHITE);
        ctx.fill_rect(&Rect::new(0.0, 0.0, W as f64, H as f64));
        for i in 0..400 {
            let x = ((i * 41) % W as usize) as f64;
            let y = ((i * 59) % H as usize) as f64;
            ctx.set_transform(Affine::translate((x, y)) * Affine::scale(1.25));
            ctx.set_paint(css::SEA_GREEN.with_alpha(0.8));
            ctx.fill_rect(&Rect::new(0.0, 0.0, 64.0, 64.0));
        }
        ctx.reset_transform();
    });

    bench("200 个图层(60% 不透明)", 20, |ctx| {
        ctx.reset();
        ctx.set_paint(css::WHITE);
        ctx.fill_rect(&Rect::new(0.0, 0.0, W as f64, H as f64));
        for i in 0..200 {
            let x = ((i * 43) % W as usize) as f64;
            let y = ((i * 61) % H as usize) as f64;
            ctx.push_opacity_layer(0.6);
            ctx.set_paint(css::ORANGE);
            ctx.fill_rect(&Rect::new(x, y, x + 96.0, y + 96.0));
            ctx.pop_layer();
        }
    });

    bench("100 个全屏渐变块", 10, |ctx| {
        ctx.reset();
        ctx.set_paint(css::WHITE);
        ctx.fill_rect(&Rect::new(0.0, 0.0, W as f64, H as f64));
        for i in 0..100 {
            let y = (i as f64) * 9.0;
            ctx.set_paint(css::MEDIUM_SEA_GREEN.with_alpha(0.05));
            ctx.fill_rect(&Rect::new(0.0, y, W as f64, y + 9.0));
        }
    });
}
