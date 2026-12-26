//! How a surface of the metallic-roughness model sends light to the eye:
//! the published formula a renderer's fragment stage follows, written
//! once here so that fixtures can compare a device's pixels with it.
//!
//! It is the model of glTF 2.0: a diffuse part (Lambert) and a specular
//! part (the GGX distribution, Smith's height-correlated visibility,
//! Schlick's Fresnel), mixed by `metallic`. Every vector is of length
//! one; light is radiance, linear, unbounded above.

type V = [f32; 3];

fn dot(a: V, b: V) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The least roughness shaded: below it the highlight of a point light is
/// narrower than a pixel and its peak overflows a half float.
pub const MIN_ROUGHNESS: f32 = 0.045;

/// What a surface is made of where it is lit, each part already the
/// material's number times its texture's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matter {
    /// Linear, each part in 0..=1.
    pub base: V,
    /// 0 for a dielectric, 1 for a metal.
    pub metallic: f32,
    /// 0 for a mirror, 1 for chalk; shaded as no less than
    /// [`MIN_ROUGHNESS`].
    pub roughness: f32,
}

impl Matter {
    /// What it reflects head on: four hundredths for a dielectric, its own
    /// colour for a metal.
    fn head_on(&self) -> V {
        self.base.map(|b| 0.04 + (b - 0.04) * self.metallic)
    }

    /// What it scatters: its colour for a dielectric, nothing for a metal.
    fn scattered(&self) -> V {
        self.base.map(|b| b * (1.0 - self.metallic))
    }

    fn alpha(&self) -> f32 {
        let r = self.roughness.clamp(MIN_ROUGHNESS, 1.0);
        r * r
    }

    /// The radiance sent along `to_eye` for each unit of irradiance that
    /// arrives from `to_light` on a surface with normal `n`, the cosine
    /// of the light's angle included: multiply by the light's irradiance
    /// on a plane facing it. Nothing where the light or the eye is behind
    /// the surface.
    pub fn lit(&self, n: V, to_eye: V, to_light: V) -> V {
        let (nl, nv) = (dot(n, to_light), dot(n, to_eye));
        if !(nl > 0.0 && nv > 0.0) {
            return [0.0; 3];
        }
        let half = [0, 1, 2].map(|k| to_eye[k] + to_light[k]);
        let long = dot(half, half).sqrt();
        // The eye and the light exactly opposite: no half way.
        if !(long > 1e-6) {
            return [0.0; 3];
        }
        let half = half.map(|x| x / long);
        let (nh, vh) = (dot(n, half).clamp(0.0, 1.0), dot(to_eye, half).clamp(0.0, 1.0));
        let a2 = self.alpha() * self.alpha();
        // GGX: how much of the surface faces half way.
        let spread = nh * nh * (a2 - 1.0) + 1.0;
        let facing = a2 / (std::f32::consts::PI * spread * spread);
        // Smith, height-correlated, with the 1 / (4 nl nv) folded in.
        let seen = 0.5 / (nl * (nv * nv * (1.0 - a2) + a2).sqrt() + nv * (nl * nl * (1.0 - a2) + a2).sqrt());
        let rise = (1.0 - vh).powi(5);
        let (head_on, scattered) = (self.head_on(), self.scattered());
        [0, 1, 2].map(|k| {
            let fresnel = head_on[k] + (1.0 - head_on[k]) * rise;
            (scattered[k] * (1.0 - fresnel) / std::f32::consts::PI + fresnel * facing * seen) * nl
        })
    }

    /// The radiance sent along `to_eye` under an environment of one
    /// radiance from every side, per unit of that radiance: the scattered
    /// part whole, and the mirrored part by the fit of Karis ("Physically
    /// Based Shading on Mobile", 2014) to the pre-integrated table.
    pub fn under_sky(&self, n: V, to_eye: V) -> V {
        let nv = dot(n, to_eye).clamp(0.0, 1.0);
        let r = self.roughness.clamp(MIN_ROUGHNESS, 1.0);
        let c0 = [-1.0, -0.0275, -0.572, 0.022];
        let c1 = [1.0, 0.0425, 1.04, -0.04];
        let q = [0, 1, 2, 3].map(|k| r * c0[k] + c1[k]);
        let a004 = (q[0] * q[0]).min((-9.28 * nv).exp2()) * q[0] + q[1];
        let (scale, bias) = (-1.04 * a004 + q[2], a004 + q[3]);
        let (head_on, scattered) = (self.head_on(), self.scattered());
        [0, 1, 2].map(|k| scattered[k] + head_on[k] * scale + bias)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn towards(polar: f32, around: f32) -> V {
        [polar.sin() * around.cos(), polar.sin() * around.sin(), polar.cos()]
    }
    const UP: V = [0.0, 0.0, 1.0];

    #[test]
    fn a_rough_dielectric_seen_and_lit_head_on_is_its_colour_over_pi_and_a_little_shine() {
        let m = Matter { base: [0.8, 0.5, 0.2], metallic: 0.0, roughness: 1.0 };
        let got = m.lit(UP, UP, UP);
        // By hand: alpha 1, so GGX is 1/pi and Smith 0.25; Fresnel head on
        // is 0.04.
        for k in 0..3 {
            let want = m.base[k] * 0.96 / std::f32::consts::PI + 0.04 * 0.25 / std::f32::consts::PI;
            assert!((got[k] - want).abs() < 1e-6, "{got:?}");
        }
    }

    #[test]
    fn swapping_the_eye_and_the_light_changes_only_the_cosine() {
        let m = Matter { base: [0.9, 0.6, 0.3], metallic: 0.7, roughness: 0.4 };
        let (eye, light) = (towards(0.3, 0.2), towards(1.1, 2.5));
        let (one, other) = (m.lit(UP, eye, light), m.lit(UP, light, eye));
        for k in 0..3 {
            // The specular part is symmetric; the diffuse part's Fresnel
            // weight is too (it depends on the half way vector alone).
            let (a, b) = (one[k] / dot(UP, light), other[k] / dot(UP, eye));
            assert!((a - b).abs() < 1e-5 * a.max(1.0), "{a} {b}");
        }
    }

    /// What a white surface sends back, gathered over every direction of
    /// the eye, of the light that reaches it at `polar` from its normal.
    /// By the symmetry tested above it is also what an eye there sees of a
    /// white surface under an even sky (the "white furnace").
    fn returned(metallic: f32, roughness: f32, polar: f32) -> f64 {
        let m = Matter { base: [1.0; 3], metallic, roughness };
        let light = towards(polar, 0.0);
        // Fine enough for a roughness of 0.3 and more: the count at a
        // third of these steps differs by under two thousandths.
        let (steps, mut sum) = (768, 0.0f64);
        for i in 0..steps {
            for j in 0..steps {
                // Even over the hemisphere by its height.
                let z = (i as f32 + 0.5) / steps as f32;
                let around = std::f32::consts::TAU * (j as f32 + 0.5) / steps as f32;
                let eye = [(1.0 - z * z).sqrt() * around.cos(), (1.0 - z * z).sqrt() * around.sin(), z];
                // lit() carries the light's cosine; gathering radiance
                // over the eye's side needs the eye's.
                sum += f64::from(m.lit(UP, eye, light)[0] * z);
            }
        }
        sum * f64::from(std::f32::consts::TAU) / f64::from(steps * steps) / f64::from(dot(UP, light))
    }

    #[test]
    fn a_white_metal_never_sends_back_more_light_than_reaches_it() {
        // The mirrored part alone, with nothing lost to Fresnel: one
        // bounce off the GGX surface loses light (most of it on chalk-rough
        // metal, where later bounces are not followed) and never makes any.
        for roughness in [1.0, 0.6, 0.3] {
            for polar in [0.0, 0.6, 1.2, 1.4] {
                let back = returned(1.0, roughness, polar);
                assert!(back > 0.25 && back <= 1.002, "roughness {roughness} at {polar}: {back}");
            }
        }
    }

    #[test]
    fn a_white_dielectric_sends_back_what_gltfs_mix_does_and_no_more() {
        // glTF weighs the scattered part by one less the Fresnel term at
        // the half way vector. That term is small wherever the eye is not
        // near the mirror direction, so nearly all the light is scattered
        // *and* what a smooth surface mirrors at a low angle is added: a
        // white dielectric returns all but nothing more up to about
        // thirty-five degrees, and up to a quarter more than arrived at
        // eighty. That is the published model, kept so that an asset
        // looks as it was authored; these bounds are its measure, and a
        // formula that added the scattered part whole would pass them
        // only by chance.
        for (roughness, polar, least, most) in [
            (1.0, 0.0, 0.96, 0.98),
            (1.0, 1.4, 0.97, 1.0),
            (0.5, 0.6, 0.99, 1.0),
            (0.5, 1.4, 1.07, 1.09),
            (0.3, 0.0, 0.99, 1.0),
            (0.3, 0.6, 0.99, 1.0),
            (0.3, 1.2, 1.07, 1.09),
            (0.3, 1.4, 1.21, 1.24),
        ] {
            let back = returned(0.0, roughness, polar);
            assert!(back >= least && back <= most, "roughness {roughness} at {polar}: {back}");
        }
    }

    #[test]
    fn behind_the_surface_nothing_is_sent_and_nothing_is_unreal() {
        let m = Matter { base: [0.5; 3], metallic: 1.0, roughness: 0.0 };
        assert_eq!(m.lit(UP, UP, [0.0, 0.0, -1.0]), [0.0; 3]);
        assert_eq!(m.lit(UP, [0.0, 0.6, -0.8], UP), [0.0; 3]);
        // Grazing, mirror-smooth, eye opposite the light: finite.
        let (eye, light) = (towards(1.5707, 0.0), towards(1.5707, std::f32::consts::PI));
        assert!(m.lit(UP, eye, light).iter().all(|x| x.is_finite()));
        assert!(m.under_sky(UP, eye).iter().all(|x| x.is_finite() && *x >= 0.0));
    }

    #[test]
    fn under_an_even_sky_chalk_is_its_colour_and_a_rough_metal_much_of_its_own() {
        let chalk = Matter { base: [0.6, 0.4, 0.2], metallic: 0.0, roughness: 1.0 };
        let got = chalk.under_sky(UP, UP);
        for k in 0..3 {
            // Scattered whole, and a few hundredths mirrored.
            assert!(got[k] >= chalk.base[k] && got[k] <= chalk.base[k] + 0.06, "{got:?}");
        }
        let metal = Matter { base: [0.9, 0.7, 0.3], metallic: 1.0, roughness: 0.5 };
        let got = metal.under_sky(UP, towards(0.5, 0.0));
        for k in 0..3 {
            // A metal scatters nothing: what it mirrors once, about
            // seven tenths at this roughness.
            assert!(got[k] > 0.6 * metal.base[k] && got[k] < 0.85 * metal.base[k], "{got:?}");
        }
    }
}
