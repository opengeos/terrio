// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Wavelength tables and unit normalization rules adapted from opengeos/HyperCoast
// (desis.py, wyvern.py, tanager.py).

//! Embedded sensor wavelength tables and spectral unit normalization helpers.

/// Nominal 235 center wavelengths (nm) for DLR DESIS L2A products.
pub const DESIS_WAVELENGTHS_NM: &[f64] = &[
    401.43, 404.1, 406.72, 409.23, 411.71, 414.24, 416.81, 419.34, 421.91, 424.54, 427.19, 429.76, 432.35, 434.88, 437.39, 439.85, 442.39,
    444.92, 447.66, 450.24, 452.79, 455.47, 458.08, 460.65, 463.18, 465.72, 468.2, 470.67, 473.26, 475.77, 478.47, 481.14, 483.7, 486.29,
    488.89, 491.45, 493.87, 496.4, 499.14, 501.65, 504.22, 506.82, 509.44, 512.05, 514.59, 517.07, 519.56, 522.09, 524.59, 527.12, 529.66,
    532.23, 534.83, 537.46, 540.05, 542.59, 545.11, 547.66, 550.28, 552.81, 555.46, 557.98, 560.52, 563.08, 565.69, 568.31, 570.9, 573.48,
    576.0, 578.5, 581.03, 583.56, 586.13, 588.68, 591.24, 593.86, 596.48, 598.94, 601.51, 604.09, 606.65, 609.16, 611.7, 614.24, 616.8,
    619.42, 622.01, 624.61, 627.08, 629.56, 632.12, 634.62, 637.14, 639.66, 642.22, 644.85, 647.47, 649.92, 652.49, 655.14, 657.62, 660.12,
    662.66, 665.2, 667.75, 670.38, 673.06, 675.7, 678.26, 680.81, 683.37, 685.77, 688.32, 690.78, 693.37, 696.01, 698.72, 701.31, 703.82,
    706.64, 709.27, 711.68, 713.92, 716.27, 718.79, 721.45, 724.11, 726.75, 729.35, 731.93, 734.27, 736.8, 739.4, 741.89, 744.42, 747.03,
    749.64, 752.17, 755.07, 757.64, 760.23, 762.86, 764.81, 767.47, 770.23, 772.61, 775.24, 777.9, 780.49, 782.98, 785.48, 788.16, 790.47,
    793.07, 795.8, 798.27, 801.06, 803.98, 806.57, 809.05, 811.6, 814.16, 816.78, 819.66, 822.71, 824.16, 827.07, 829.08, 832.1, 834.78,
    836.59, 839.97, 841.87, 844.56, 847.63, 849.83, 852.36, 855.27, 857.78, 860.2, 862.77, 865.34, 867.87, 870.49, 873.08, 875.67, 878.66,
    881.42, 882.98, 885.21, 887.98, 890.82, 893.95, 895.87, 898.26, 901.1, 903.66, 905.88, 908.53, 911.52, 914.67, 916.46, 918.28, 920.83,
    923.74, 926.97, 929.56, 931.75, 934.39, 937.19, 939.3, 941.82, 944.64, 947.18, 949.48, 951.8, 954.12, 957.21, 959.47, 962.2, 965.32,
    968.0, 970.33, 972.8, 975.93, 978.52, 979.9, 981.89, 984.74, 988.77, 991.56, 993.05, 995.54, 997.82, 999.98,
];

/// Nominal 23 center wavelengths (nm) for Wyvern Dragonette-1 products.
pub const WYVERN_DRAGONETTE1_WAVELENGTHS_NM: &[f64] = &[
    503.0, 510.0, 519.0, 535.0, 549.0, 570.0, 584.0, 600.0, 614.0, 635.0, 649.0, 660.0, 669.0, 679.0, 690.0, 699.0, 711.0, 722.0, 734.0,
    750.0, 764.0, 782.0, 799.0,
];

/// Nominal 31 center wavelengths (nm) for Wyvern Dragonette-3 products.
pub const WYVERN_DRAGONETTE3_WAVELENGTHS_NM: &[f64] = &[
    445.0, 464.0, 480.0, 490.0, 503.0, 510.0, 519.0, 534.0, 550.0, 569.0, 585.0, 600.0, 614.0, 634.0, 650.0, 659.0, 669.0, 679.0, 689.0,
    700.0, 712.0, 722.0, 734.0, 749.0, 764.0, 781.0, 799.0, 814.0, 832.0, 849.0, 869.0,
];

/// Rounds a wavelength to two decimal places (matching HyperCoast's coordinate rounding).
pub(crate) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Converts wavelength values to nanometers using declared units or a magnitude heuristic (`max < 10` -> micrometers).
pub(crate) fn ensure_nm(values: &[f64], units: Option<&str>) -> Vec<f64> {
    let scale = match units.map(|u| u.to_ascii_lowercase()) {
        Some(u) if u.contains("nm") || u.contains("nanometer") => 1.0,
        Some(u) if u.contains("um") || u.contains("µm") || u.contains("micron") || u.contains("micrometer") => 1000.0,
        _ => {
            let max_v = values.iter().copied().filter(|v| v.is_finite()).fold(f64::NEG_INFINITY, f64::max);
            if max_v.is_finite() && max_v < 10.0 { 1000.0 } else { 1.0 }
        }
    };
    values.iter().map(|&v| v * scale).collect()
}

/// Converts FWHM values to nanometers using declared units or a magnitude heuristic (`max < 1` -> micrometers).
pub(crate) fn ensure_fwhm_nm(values: &[f64], units: Option<&str>) -> Vec<f64> {
    let scale = match units.map(|u| u.to_ascii_lowercase()) {
        Some(u) if u.contains("nm") || u.contains("nanometer") => 1.0,
        Some(u) if u.contains("um") || u.contains("µm") || u.contains("micron") || u.contains("micrometer") => 1000.0,
        _ => {
            let max_v = values.iter().copied().filter(|v| v.is_finite()).fold(f64::NEG_INFINITY, f64::max);
            if max_v.is_finite() && max_v < 1.0 { 1000.0 } else { 1.0 }
        }
    };
    values.iter().map(|&v| v * scale).collect()
}
