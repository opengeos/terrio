// SPDX-FileCopyrightText: PROJ contributors
// SPDX-FileCopyrightText: Copyright (c) 1995, Gerald Evenden
// SPDX-FileCopyrightText: Copyright (c) 2014 Bojan Savric
// SPDX-FileCopyrightText: Copyright (c) 2016, Kristian Evers
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: Apache-2.0 AND MIT
//
// Derived from (translated to Rust and modified):
//   PROJ 9.9.0 (patterson.cpp, by Bojan Savric, under Apache-2.0):
//     src/projections/aitoff.cpp
//     src/projections/collg.cpp
//     src/projections/crast.cpp
//     src/projections/eck1.cpp
//     src/projections/eck2.cpp
//     src/projections/eck3.cpp
//     src/projections/eck5.cpp
//     src/projections/fahey.cpp
//     src/projections/hammer.cpp
//     src/projections/hatano.cpp
//     src/projections/lagrng.cpp
//     src/projections/loxim.cpp
//     src/projections/mbtfpp.cpp
//     src/projections/mbtfpq.cpp
//     src/projections/natearth2.cpp
//     src/projections/nell.cpp
//     src/projections/nell_h.cpp
//     src/projections/patterson.cpp
//     src/projections/putp2.cpp
//     src/projections/putp3.cpp
//     src/projections/putp5.cpp
//     src/projections/putp6.cpp
//     src/projections/sts.cpp
//     src/projections/tcea.cpp
//     src/projections/times.cpp
//     src/projections/tobmerc.cpp
//     src/projections/tpeqd.cpp
//     src/projections/urmfps.cpp
//     src/projections/wag2.cpp
//     src/projections/wag3.cpp
//     src/aasincos.cpp

//! World projections PROJ computes on the sphere only: the pseudocylindrical ones, by two
//! functions of the latitude and the northing ([`Pseudocylindrical`]), and a few others.

use super::*;

/// Builds the projection `name`; `Ok(None)` when it is not one of this module's.
pub(super) fn build(name: &str, s: &mut Setup<'_>) -> Result<Option<Box<dyn Proj>>> {
    Ok(Some(match name {
        "eck1" => linear(0.92131773192356127802, |phi| 0.92131773192356127802 * (1.0 - std::f64::consts::FRAC_1_PI * phi.abs())),
        "eck3" => eck3(0.42223820031577120149, 0.84447640063154240298, 1.0, 0.4052847345693510857755),
        "kav7" => eck3(0.8660254037844, 1.0, 0.0, 0.30396355092701331433),
        "wag6" => eck3(1.0, 1.0, 0.0, 0.30396355092701331433),
        "putp1" => eck3(1.89490, 0.94745, -0.5, 0.30396355092701331433),
        "eck5" => linear(0.88202554344910296438, |phi| 0.44101277172455148219 * (1.0 + phi.cos())),
        "putp3" => putp3(4.0),
        "putp3p" => putp3(2.0),
        "putp5" => putp5(2.0, 1.0),
        "putp5p" => putp5(1.5, 0.5),
        "wag3" => {
            let ts = s.p.angle("lat_ts").unwrap_or(0.0);
            let cx = ts.cos() / (2.0 * ts / 3.0).cos();
            linear(1.0, move |phi| cx * (2.0 / 3.0 * phi).cos())
        }
        "fouc" => sts(2.0, 2.0, true),
        "kav5" => sts(1.50488, 1.35439, false),
        "qua_aut" => sts(2.0, 2.0, false),
        "mbt_s" => sts(1.48875, 1.36509, false),
        "wag1" => {
            let n = 0.8660254037844386467637231707;
            wagner(0.8773826753, 1.139753528477 / n, n, 1.0)
        }
        "wag2" => wagner(0.92483, 1.38725, 0.88022, 0.88550),
        "putp2" => putp2(),
        "putp6" => putp6(1.01346, 0.91910, 4.0, 2.1471437182129378784, 2.0),
        "putp6p" => putp6(0.44329, 0.80404, 6.0, 5.61125, 3.0),
        "collg" => collg(),
        "crast" => crast(),
        "eck2" => eck2(),
        "fahey" => fahey(),
        "hatano" => hatano(),
        "loxim" => loxim(s.p.angle("lat_1").unwrap_or(0.0))?,
        "mbtfpp" => mbtfpp(),
        "mbtfpq" => mbtfpq(),
        "natearth2" => natearth2(),
        "nell" => nell(),
        "nell_h" => nell_h(),
        "patterson" => patterson(),
        "times" => times(),
        "tobmerc" => tobmerc(s.k0),
        "aitoff" => Box::new(Aitoff { over: s.p.has("over") }),
        "hammer" => Box::new(Hammer::new(s)?),
        "lagrng" => Box::new(Lagrange::new(s)?),
        "tcea" => Box::new(Tcea { k0: s.k0, phi0: s.phi0 }),
        "tpeqd" => Box::new(Tpeqd::new(s)?),
        _ => return Ok(None),
    }))
}

/// A projection whose parallels are straight and evenly divided by the meridians.
struct Pseudocylindrical<F, G> {
    /// The easting per radian of longitude, and the northing, at a latitude.
    forward: F,
    /// The easting per radian of longitude, and the latitude, at a northing. An infinite scale
    /// puts every point of the parallel on the central meridian.
    inverse: G,
}

impl<F, G> std::fmt::Debug for Pseudocylindrical<F, G> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pseudocylindrical")
    }
}

type Parallel = Option<(f64, f64)>;

impl<F: Fn(f64) -> Parallel + Send + Sync, G: Fn(f64) -> Parallel + Send + Sync> Proj for Pseudocylindrical<F, G> {
    fn fwd(&self, lam: f64, phi: f64) -> Option<(f64, f64)> {
        let (scale, y) = (self.forward)(phi)?;
        Some((lam * scale, y)).filter(|(x, y)| x.is_finite() && y.is_finite())
    }

    fn inv(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let (scale, phi) = (self.inverse)(y)?;
        Some((x / scale, phi)).filter(|(lam, phi)| lam.is_finite() && phi.is_finite())
    }
}

fn pseudocylindrical(
    forward: impl Fn(f64) -> Parallel + Send + Sync + 'static,
    inverse: impl Fn(f64) -> Parallel + Send + Sync + 'static,
) -> Box<dyn Proj> {
    Box::new(Pseudocylindrical { forward, inverse })
}

/// Parallels spaced evenly, `cy` per radian of latitude.
fn linear(cy: f64, scale: impl Fn(f64) -> f64 + Send + Sync + Copy + 'static) -> Box<dyn Proj> {
    pseudocylindrical(move |phi| Some((scale(phi), cy * phi)), move |y| Some((scale(y / cy), y / cy)))
}

/// `asin` of a value that rounding may put outside [-1, 1] by up to `limit` - 1; none beyond.
fn asin_within(v: f64, limit: f64) -> Option<f64> {
    if v.abs() < 1.0 { Some(v.asin()) } else { (v.abs() <= limit).then(|| HALFPI.copysign(v)) }
}

/// PROJ's `aacos`: none outside [-1, 1] by more than rounding.
fn aacos(v: f64) -> Option<f64> {
    (v.abs() <= 1.0 + 1e-14).then(|| v.clamp(-1.0, 1.0).acos())
}

/// PROJ's Newton iterations: subtracts `step` until it is under `tolerance`. The value, and
/// whether it converged within `iterations`.
fn newton(start: f64, iterations: u32, tolerance: f64, step: impl Fn(f64) -> f64) -> (f64, bool) {
    let mut v = start;
    for _ in 0..iterations {
        let d = step(v);
        v -= d;
        if d.abs() < tolerance {
            return (v, true);
        }
    }
    (v, false)
}

/// Eckert III, Kavrayskiy VII, Wagner VI and Putniņš P1.
fn eck3(cx: f64, cy: f64, a: f64, b: f64) -> Box<dyn Proj> {
    linear(cy, move |phi| cx * (a + (1.0 - b * phi * phi).max(0.0).sqrt()))
}

/// Putniņš P3 and P3′.
fn putp3(a: f64) -> Box<dyn Proj> {
    const C: f64 = 0.79788456;
    linear(C, move |phi| C * (1.0 - a * 0.1013211836 * phi * phi))
}

/// Putniņš P5 and P5′.
fn putp5(a: f64, b: f64) -> Box<dyn Proj> {
    const C: f64 = 1.01346;
    linear(C, move |phi| C * (a - b * (1.0 + 1.2158542 * phi * phi).sqrt()))
}

/// The sine-tangent series: Foucaut (`tan_mode`), Kavrayskiy V, quartic authalic and
/// McBryde-Thomas flat-polar sine (no. 1).
fn sts(p: f64, q: f64, tan_mode: bool) -> Box<dyn Proj> {
    // At a latitude and its reduced one.
    let scale = move |phi: f64, reduced: f64| {
        let c = reduced.cos();
        q / p * phi.cos() * if tan_mode { c * c } else { 1.0 / c }
    };
    pseudocylindrical(
        move |phi| {
            let t = phi * (1.0 / q);
            Some((scale(phi, t), p * if tan_mode { t.tan() } else { t.sin() }))
        },
        move |y| {
            let t = if tan_mode { (y / p).atan() } else { aasin_checked(y / p)? };
            let phi = t / (1.0 / q);
            Some((scale(phi, t), phi))
        },
    )
}

/// Wagner I and II: the sinusoidal projection at the latitude asin(n sin(m φ)).
fn wagner(cx: f64, cy: f64, n: f64, m: f64) -> Box<dyn Proj> {
    pseudocylindrical(
        move |phi| {
            let t = aasin_checked(n * (m * phi).sin())?;
            Some((cx * t.cos(), cy * t))
        },
        move |y| {
            let t = y / cy;
            Some((cx * t.cos(), aasin_checked(t.sin() / n)? / m))
        },
    )
}

/// Putniņš P2.
fn putp2() -> Box<dyn Proj> {
    const CX: f64 = 1.89490;
    const CY: f64 = 1.71848;
    const CP: f64 = 0.6141848493043784;
    pseudocylindrical(
        |phi| {
            let p = CP * phi.sin();
            let phi2 = phi * phi;
            let start = phi * (0.615709 + phi2 * (0.00909953 + phi2 * 0.0046292));
            let (t, converged) = newton(start, 10, 1e-10, |t| {
                let (s, c) = t.sin_cos();
                (t + s * (c - 1.0) - p) / (1.0 + c * (c - 1.0) - s * s)
            });
            let t = if converged { t } else { (PI / 3.0).copysign(t) };
            Some((CX * (t.cos() - 0.5), CY * t.sin()))
        },
        |y| {
            let t = aasin_checked(y / CY)?;
            let c = t.cos();
            Some((CX * (c - 0.5), aasin_checked((t + t.sin() * (c - 1.0)) / CP)?))
        },
    )
}

/// Putniņš P6 and P6′.
fn putp6(cx: f64, cy: f64, a: f64, b: f64, d: f64) -> Box<dyn Proj> {
    let root = |t: f64| (1.0 + t * t).sqrt();
    pseudocylindrical(
        move |phi| {
            let p = b * phi.sin();
            let (t, converged) = newton(phi * 1.10265779, 10, 1e-10, |t| {
                let r = root(t);
                ((a - r) * t - (t + r).ln() - p) / (a - 2.0 * r)
            });
            let t = if converged { t } else { 3f64.sqrt().copysign(p) };
            Some((cx * (d - root(t)), cy * t))
        },
        move |y| {
            let t = y / cy;
            let r = root(t);
            Some((cx * (d - r), aasin_checked(((a - r) * t - (t + r).ln()) / b)?))
        },
    )
}

/// Collignon.
fn collg() -> Box<dyn Proj> {
    const FXC: f64 = std::f64::consts::FRAC_2_SQRT_PI;
    const FYC: f64 = 1.77245385090551602729;
    pseudocylindrical(
        |phi| {
            let r = (1.0 - phi.sin()).max(0.0).sqrt();
            Some((FXC * r, FYC * (1.0 - r)))
        },
        |y| {
            let r = y / FYC - 1.0;
            let phi = asin_within(1.0 - r * r, 1.0000001)?;
            let r2 = 1.0 - phi.sin();
            Some((if r2 <= 0.0 { f64::INFINITY } else { FXC * r2.sqrt() }, phi))
        },
    )
}

/// Craster parabolic (Putniņš P4).
fn crast() -> Box<dyn Proj> {
    let scale = |third: f64| 0.97720502380583984317 * (2.0 * (third + third).cos() - 1.0);
    pseudocylindrical(
        move |phi| Some((scale(phi / 3.0), 3.06998012383946546542 * (phi / 3.0).sin())),
        move |y| {
            let third = (y * 0.32573500793527994772).asin();
            Some((scale(third), 3.0 * third))
        },
    )
}

/// Eckert II.
fn eck2() -> Box<dyn Proj> {
    const FXC: f64 = 0.46065886596178063902;
    const FYC: f64 = 1.44720250911653531871;
    pseudocylindrical(
        |phi| {
            let r = (4.0 - 3.0 * phi.abs().sin()).sqrt();
            Some((FXC * r, (FYC * (2.0 - r)).copysign(phi)))
        },
        |y| {
            let r = 2.0 - y.abs() / FYC;
            Some((FXC * r, asin_within((4.0 - r * r) / 3.0, 1.0000001)?.copysign(y)))
        },
    )
}

/// Fahey.
fn fahey() -> Box<dyn Proj> {
    pseudocylindrical(
        |phi| {
            let t = (0.5 * phi).tan();
            Some((0.819152 * (1.0 - t * t).max(0.0).sqrt(), 1.819152 * t))
        },
        |y| {
            let t = y / 1.819152;
            let d = 1.0 - t * t;
            Some((if d.abs() < 1e-6 { f64::INFINITY } else { 0.819152 * d.sqrt() }, 2.0 * t.atan()))
        },
    )
}

/// Hatano asymmetrical equal-area: other constants south of the equator.
fn hatano() -> Box<dyn Proj> {
    const FXC: f64 = 0.85;
    const LIMIT: f64 = 1.000001;
    pseudocylindrical(
        |phi| {
            let c = phi.sin() * if phi < 0.0 { 2.43763 } else { 2.67595 };
            let (t, _) = newton(phi, 20, 1e-7, |t| (t + t.sin() - c) / (1.0 + t.cos()));
            let t = 0.5 * t;
            Some((FXC * t.cos(), t.sin() * if t < 0.0 { 1.93052 } else { 1.75859 }))
        },
        |y| {
            let (ry, rc) =
                if y < 0.0 { (0.51799515156538134803, 0.41023453108141924738) } else { (0.56863737426006061674, 0.37369906014686373063) };
            let t = asin_within(y * ry, LIMIT)?;
            let twice = t + t;
            Some((FXC * t.cos(), asin_within((twice + twice.sin()) * rc, LIMIT)?))
        },
    )
}

/// Loximuthal, on the parallel `phi1`.
fn loxim(phi1: f64) -> Result<Box<dyn Proj>> {
    const EPS: f64 = 1e-8;
    let cosphi1 = phi1.cos();
    if cosphi1 < EPS {
        return Err(err("loxim: |lat_1| should be < 90°"));
    }
    let tanphi1 = (FORTPI + 0.5 * phi1).tan();
    // None on a pole, which is a point.
    let scale = move |phi: f64, y: f64| {
        let half = FORTPI + 0.5 * phi;
        if y.abs() < EPS {
            Some(cosphi1)
        } else if half.abs() < EPS || (half.abs() - HALFPI).abs() < EPS {
            None
        } else {
            Some(y / (half.tan() / tanphi1).ln())
        }
    };
    Ok(pseudocylindrical(
        move |phi| Some((scale(phi, phi - phi1).unwrap_or(0.0), phi - phi1)),
        move |y| Some((scale(y + phi1, y).unwrap_or(f64::INFINITY), y + phi1)),
    ))
}

/// McBryde-Thomas flat-polar parabolic.
fn mbtfpp() -> Box<dyn Proj> {
    const CS: f64 = 0.95257934441568037152;
    const FYC: f64 = 3.40168025708304504493;
    const LIMIT: f64 = 1.0000001;
    let scale = |third: f64| 0.92582009977255146156 * (2.0 * (2.0 * third).cos() - 1.0);
    pseudocylindrical(
        move |phi| {
            let third = (CS * phi.sin()).asin() / 3.0;
            Some((scale(third), FYC * third.sin()))
        },
        move |y| {
            let third = asin_within(y / FYC, LIMIT)?;
            Some((scale(third), asin_within((3.0 * third).sin() / CS, LIMIT)?))
        },
    )
}

/// McBryde-Thomas flat-polar quartic.
fn mbtfpq() -> Box<dyn Proj> {
    const LIMIT: f64 = 1.000001;
    let scale = |t: f64| 0.31245971410378249250 * (1.0 + 2.0 * t.cos() / (0.5 * t).cos());
    pseudocylindrical(
        move |phi| {
            let c = 1.70710678118654752440 * phi.sin();
            let (t, _) = newton(phi, 20, 1e-7, |t| ((0.5 * t).sin() + t.sin() - c) / (0.5 * (0.5 * t).cos() + t.cos()));
            Some((scale(t), 1.87475828462269495505 * (0.5 * t).sin()))
        },
        move |y| {
            let s = 0.53340209679417701685 * y;
            let t = 2.0 * asin_within(s, LIMIT)?;
            Some((scale(t), asin_within(0.58578643762690495119 * (s.clamp(-1.0, 1.0) + t.sin()), LIMIT)?))
        },
    )
}

/// Natural Earth II, Tom Patterson's projection in the polynomial form of Bojan Šavrič and
/// Bernhard Jenny, ported to PROJ by Bojan Šavrič.
fn natearth2() -> Box<dyn Proj> {
    const A: [f64; 6] = [0.84719, -0.13063, -0.04515, 0.05494, -0.02326, 0.00331];
    const B: [f64; 4] = [1.01183, -0.02625, 0.01926, -0.00396];
    /// The northing of the pole line.
    const MAX_Y: f64 = 0.84719 * 0.535117535153096 * PI;
    let scale = |phi: f64| {
        let p2 = phi * phi;
        let p6 = p2 * p2 * p2;
        A[0] + A[1] * p2 + p6 * p6 * (A[2] + p2 * (A[3] + p2 * (A[4] + p2 * A[5])))
    };
    // B[0] + φ⁸ (c1 + c2 φ² + c3 φ⁴): the northing over φ, and its derivative with other factors.
    let series = |phi: f64, c1: f64, c2: f64, c3: f64| {
        let p2 = phi * phi;
        let p4 = p2 * p2;
        B[0] + p4 * p4 * (c1 + c2 * p2 + c3 * p4)
    };
    let northing = move |phi: f64| phi * series(phi, B[1], B[2], B[3]);
    pseudocylindrical(
        move |phi| Some((scale(phi), northing(phi))),
        move |y| {
            let y = y.clamp(-MAX_Y, MAX_Y);
            let (phi, converged) = newton(y, 100, 1e-11, |phi| (northing(phi) - y) / series(phi, 9.0 * B[1], 11.0 * B[2], 13.0 * B[3]));
            converged.then(|| (scale(phi), phi))
        },
    )
}

/// Nell.
fn nell() -> Box<dyn Proj> {
    pseudocylindrical(
        |phi| {
            let k = 2.0 * phi.sin();
            let phi2 = phi * phi;
            let start = phi * (1.00371 + phi2 * (-0.0935382 + phi2 * -0.011412));
            let (t, _) = newton(start, 10, 1e-7, |t| (t + t.sin() - k) / (1.0 + t.cos()));
            Some((0.5 * (1.0 + t.cos()), t))
        },
        |y| Some((0.5 * (1.0 + y.cos()), aasin_checked(0.5 * (y + y.sin()))?)),
    )
}

/// Nell-Hammer.
fn nell_h() -> Box<dyn Proj> {
    let scale = |phi: f64| 0.5 * (1.0 + phi.cos());
    pseudocylindrical(
        move |phi| Some((scale(phi), 2.0 * (phi - (0.5 * phi).tan()))),
        move |y| {
            let p = 0.5 * y;
            let (phi, converged) = newton(0.0, 9, 1e-7, |phi| {
                let c = (0.5 * phi).cos();
                (phi - (0.5 * phi).tan() - p) / (1.0 - 0.5 / (c * c))
            });
            Some(if converged { (scale(phi), phi) } else { (0.5, HALFPI.copysign(p)) })
        },
    )
}

/// Patterson cylindrical, Tom Patterson's projection in the polynomial form of Bojan Šavrič and
/// Bernhard Jenny, ported to PROJ by Micah Cochran.
fn patterson() -> Box<dyn Proj> {
    const K: [f64; 4] = [1.0148, 0.23185, -0.14499, 0.02406];
    /// The northing of the pole line.
    const MAX_Y: f64 = 1.790857183;
    let series = |phi: f64, c1: f64, c2: f64, c3: f64| {
        let p2 = phi * phi;
        K[0] + p2 * p2 * (c1 + p2 * (c2 + c3 * p2))
    };
    let northing = move |phi: f64| phi * series(phi, K[1], K[2], K[3]);
    pseudocylindrical(
        move |phi| Some((1.0, northing(phi))),
        move |y| {
            let target = y.clamp(-MAX_Y, MAX_Y);
            let (phi, converged) = newton(y, 100, 1e-11, |phi| (northing(phi) - target) / series(phi, 5.0 * K[1], 7.0 * K[2], 9.0 * K[3]));
            converged.then_some((1.0, phi))
        },
    )
}

/// Times.
fn times() -> Box<dyn Proj> {
    let scale = |t: f64| {
        let s = (FORTPI * t).sin();
        0.74482 - 0.34588 * s * s
    };
    pseudocylindrical(
        move |phi| {
            let t = (phi / 2.0).tan();
            Some((scale(t), 1.70711 * t))
        },
        move |y| {
            let t = y / 1.70711;
            Some((scale(t), 2.0 * t.atan()))
        },
    )
}

/// Tobler-Mercator.
fn tobmerc(k0: f64) -> Box<dyn Proj> {
    let scale = move |phi: f64| k0 * phi.cos() * phi.cos();
    pseudocylindrical(
        move |phi| (phi.abs() < HALFPI).then(|| (scale(phi), k0 * asinh(phi.tan()))),
        move |y| {
            let phi = (y / k0).sinh().atan();
            Some((scale(phi), phi))
        },
    )
}

/// Aitoff. (Winkel Tripel, its mean with the equirectangular projection, is [`Wintri`].)
#[derive(Debug)]
struct Aitoff {
    /// `+over`: longitudes past the antimeridian are kept.
    over: bool,
}

impl Proj for Aitoff {
    fn fwd(&self, lam: f64, phi: f64) -> Option<(f64, f64)> {
        Some(aitoff_forward(lam, phi))
    }

    fn inv(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        // Robert Kleffner's closed form.
        let half_x = 0.5 * x;
        let alpha = half_x.hypot(y);
        let (sin_alpha, cos_alpha) = alpha.sin_cos();
        if !alpha.is_finite() || alpha > PI || sin_alpha < 0.0 {
            return None;
        }
        let phi = if alpha == 0.0 { y } else { (y / alpha * sin_alpha).asin() };
        let lam = 2.0 * (half_x * sin_alpha).atan2(alpha * cos_alpha);
        // PROJ reads the world a second time in a ring around the map, and wraps the longitude. A
        // point there is refused, as GDAL's warp leaves it out.
        (self.over || lam.abs() <= PI + 1e-10).then_some((lam, phi))
    }
}

/// Hammer and Eckert-Greifendorff.
#[derive(Debug)]
struct Hammer {
    w: f64,
    m: f64,
    rm: f64,
}

impl Hammer {
    fn new(s: &Setup<'_>) -> Result<Self> {
        let positive = |key: &str, default: f64| match s.p.f64(key).map_or(default, f64::abs) {
            v if v > 0.0 => Ok(v),
            _ => Err(err(&format!("hammer: {key} should be > 0"))),
        };
        let (w, m) = (positive("W", 0.5)?, positive("M", 1.0)?);
        Ok(Self { w, m: m / w, rm: 1.0 / m })
    }
}

impl Proj for Hammer {
    fn fwd(&self, lam: f64, phi: f64) -> Option<(f64, f64)> {
        let cosphi = phi.cos();
        let lam = lam * self.w;
        let denom = 1.0 + cosphi * lam.cos();
        if denom == 0.0 {
            return None;
        }
        let d = (2.0 / denom).sqrt();
        Some((self.m * d * cosphi * lam.sin(), self.rm * d * phi.sin()))
    }

    fn inv(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        // The inverse of `fwd` for any `+M`, which PROJ 9.9.0's leaves out (the same for its default, 1).
        let (wx, y) = (x / self.m, y / self.rm);
        let z = (1.0 - 0.25 * wx * wx - 0.25 * y * y).sqrt();
        let c = 2.0 * z * z - 1.0;
        // NaN outside the image, and PROJ refuses the circle a quarter turn from the centre.
        if z.is_nan() || c.abs() < 1e-10 {
            return None;
        }
        Some(((wx * z).atan2(c) / self.w, aasin_checked(z * y)?))
    }
}

/// Lagrange.
#[derive(Debug)]
struct Lagrange {
    a1: f64,
    w: f64,
}

impl Lagrange {
    fn new(s: &Setup<'_>) -> Result<Self> {
        let w = s.p.f64("W").unwrap_or(2.0);
        if w.is_nan() || w <= 0.0 {
            return Err(err("lagrng: W should be > 0"));
        }
        let sin_phi1 = s.p.angle("lat_1").unwrap_or(0.0).sin();
        if (sin_phi1.abs() - 1.0).abs() < 1e-10 {
            return Err(err("lagrng: |lat_1| should be < 90°"));
        }
        Ok(Self { a1: ((1.0 - sin_phi1) / (1.0 + sin_phi1)).powf(0.5 / w), w })
    }
}

impl Proj for Lagrange {
    fn fwd(&self, lam: f64, phi: f64) -> Option<(f64, f64)> {
        let sin_phi = phi.sin();
        if (sin_phi.abs() - 1.0).abs() < 1e-10 {
            return Some((0.0, 2f64.copysign(phi)));
        }
        let v = self.a1 * ((1.0 + sin_phi) / (1.0 - sin_phi)).powf(0.5 / self.w);
        let lam = lam / self.w;
        let c = 0.5 * (v + 1.0 / v) + lam.cos();
        (c >= 1e-10).then(|| (2.0 * lam.sin() / c, (v - 1.0 / v) / c))
    }

    fn inv(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        if (y.abs() - 2.0).abs() < 1e-10 {
            return Some((0.0, HALFPI.copysign(y)));
        }
        let x2 = x * x;
        let (p, m) = (2.0 + y, 2.0 - y);
        let c = p * m - x2;
        if c.abs() < 1e-10 {
            return None;
        }
        let ratio = (p * p + x2) / (self.a1 * self.a1 * (m * m + x2));
        Some((self.w * (4.0 * x).atan2(c), 2.0 * ratio.powf(0.5 * self.w).atan() - HALFPI))
    }
}

/// Transverse cylindrical equal-area.
#[derive(Debug)]
struct Tcea {
    k0: f64,
    phi0: f64,
}

impl Proj for Tcea {
    fn fwd(&self, lam: f64, phi: f64) -> Option<(f64, f64)> {
        Some((phi.cos() * lam.sin() / self.k0, self.k0 * (phi.tan().atan2(lam.cos()) - self.phi0)))
    }

    fn inv(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let (x, y) = (x * self.k0, y / self.k0 + self.phi0);
        let t = (1.0 - x * x).sqrt();
        // NaN outside the image.
        (!t.is_nan()).then(|| (x.atan2(t * y.cos()), (t * y.sin()).asin()))
    }
}

/// Two-point equidistant, between (`lon_1`, `lat_1`) and (`lon_2`, `lat_2`).
#[derive(Debug)]
struct Tpeqd {
    cp1: f64,
    sp1: f64,
    cp2: f64,
    sp2: f64,
    /// Half the difference of longitude of the points.
    dlam2: f64,
    /// Half their distance.
    hz0: f64,
    ca: f64,
    sa: f64,
    lp: f64,
    lamc: f64,
}

impl Tpeqd {
    fn new(s: &mut Setup<'_>) -> Result<Self> {
        let angle = |key: &str| s.p.angle(key).unwrap_or(0.0);
        let (phi1, lam1, phi2, lam2) = (angle("lat_1"), angle("lon_1"), angle("lat_2"), angle("lon_2"));
        if phi1 == phi2 && lam1 == lam2 {
            return Err(err("tpeqd: the 2 points should be distinct"));
        }
        s.lam0 = adjlon(0.5 * (lam1 + lam2));
        let dlam = adjlon(lam2 - lam1);
        let ((sp1, cp1), (sp2, cp2)) = (phi1.sin_cos(), phi2.sin_cos());
        // The second point from the first: its distance and azimuth.
        let (east, north) = (cp2 * dlam.sin(), cp1 * sp2 - sp1 * cp2 * dlam.cos());
        let z0 = (east * east + north * north).sqrt().atan2(sp1 * sp2 + cp1 * cp2 * dlam.cos());
        if z0 == 0.0 {
            return Err(err("tpeqd: the 2 points should be distinct (one pole has any longitude)"));
        }
        let hz0 = 0.5 * z0;
        let (sin_a12, cos_a12) = east.atan2(north).sin_cos();
        let (sa, ca) = aasin(cp1 * sin_a12).sin_cos();
        let dlam2 = 0.5 * dlam;
        let lp = adjlon((cp1 * cos_a12).atan2(sp1) - hz0);
        let lamc = HALFPI - (sin_a12 * sp1).atan2(cos_a12) - dlam2;
        Ok(Self { cp1, sp1, cp2, sp2, dlam2, hz0, ca, sa, lp, lamc })
    }
}

impl Proj for Tpeqd {
    fn fwd(&self, lam: f64, phi: f64) -> Option<(f64, f64)> {
        let (sp, cp) = phi.sin_cos();
        let (dl1, dl2) = (lam + self.dlam2, lam - self.dlam2);
        let z1 = aacos(self.sp1 * sp + self.cp1 * cp * dl1.cos())?.powi(2);
        let z2 = aacos(self.sp2 * sp + self.cp2 * cp * dl2.cos())?.powi(2);
        let z0 = 2.0 * self.hz0;
        let t = z1 - z2;
        let x = 0.5 / z0 * t;
        let t = z0 * z0 - t;
        let y = 0.5 / z0 * (4.0 * z0 * z0 * z2 - t * t).max(0.0).sqrt();
        // The side of the line between the points.
        let side =
            self.cp1 * self.cp2 * (2.0 * self.dlam2).sin() * sp - cp * (self.cp1 * self.sp2 * dl1.sin() - self.sp1 * self.cp2 * dl2.sin());
        Some((x, if side < 0.0 { -y } else { y }))
    }

    fn inv(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let cz1 = y.hypot(x + self.hz0).cos();
        let cz2 = y.hypot(x - self.hz0).cos();
        let (s, d) = ((cz1 + cz2) * self.hz0.tan(), cz1 - cz2);
        // Relative to the great circle through the points, then on the globe.
        let phi = aacos(s.hypot(d) * (0.5 / self.hz0.sin()))?;
        let (sp, cp) = if y < 0.0 { -phi } else { phi }.sin_cos();
        let (sl, cl) = (-d.atan2(s) - self.lp).sin_cos();
        let phi = aasin_checked(self.sa * sp + self.ca * cp * cl)?;
        Some(((cp * sl).atan2(self.sa * cp * cl - self.ca * sp) + self.lamc, phi))
    }
}
