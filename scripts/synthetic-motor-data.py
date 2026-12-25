#!/usr/bin/env python3
"""Write the SYNTHETIC hybrid motor data in src/bay/model/synthetic/.

These files are placeholders so a clean checkout builds and its tests run. They are invented round numbers and
simple formulas, not the team's motor, CEA surface or grain print. The real files (src/bay/model/hybrid_motor.json,
sweet_v6_cea.json, sweet_v6_grain.json, hybrid_vectors.json) stay out of git; build.rs uses them when all four
are present. Run: python3 scripts/synthetic-motor-data.py
"""
import json
import math
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "src" / "bay" / "model" / "synthetic"
NOTE = "SYNTHETIC placeholder data (scripts/synthetic-motor-data.py): invented round numbers, NOT the team's motor. Simulator results flown on it are not predictions."


def v(value, unit=""):
    return {"value": value, "unit": unit, "source": "synthetic placeholder"}


def spec():
    grain_common = {"grain_length_m": v(0.4, "m"), "grain_od_m": v(0.1, "m"), "paraffin_rho": v(800.0, "kg/m^3"),
                    "abs_rho": v(1150.0, "kg/m^3"), "abs_profile": v("gyroid_print")}
    return {
        "_about": NOTE,
        "_synthetic": True,
        "geometry": {
            "tank_volume_l": v(12.0, "L"), "tank_id_m": v(0.12, "m"), "tank_wall_kg": v(5.0, "kg"), "wall_cp": v(780.0, "J/kg/K"),
            "valve_cd": v(0.6), "valve_area_m2": v(2.0e-4, "m^2"), "injector_holes": v(24.0),
            "injector_hole_d_m": v(0.0015, "m"), "injector_cd": {**v(0.55), "sigma": 0.1}, "throat_d_m": v(0.03, "m"),
            "exit_d_m": v(0.067, "m"), "nozzle_half_angle_deg": v(15.0, "deg"), "throat_erosion_m_per_s": v(0.0, "m/s"),
            "paraffin_a": v(1.5e-4), "paraffin_n": v(0.5), "abs_a": v(3.0e-5), "abs_n": v(0.6),
            "tank_aft_from_nozzle_exit_m": v(1.5, "m"), "grain_aft_from_nozzle_exit_m": v(0.2, "m"),
            "test_ambient_pa": v(85000.0, "Pa"),
        },
        "model": {
            "eta_cstar": {**v(0.7), "sigma": 0.05}, "eta_nozzle": v(0.8), "wall_coupling": {**v(0.5), "sigma": 0.2},
            "fill_scale": {**v(1.0), "sigma": 0.05}, "vapour_cd_scale": {**v(1.0), "sigma": 0.2},
            "regression_scale": {**v(1.0), "sigma": 0.2}, "ignition_delay_s": v(0.2, "s"), "end_dp_pa": v(50000.0, "Pa"),
            "max_burn_s": v(15.0, "s"),
        },
        "grains": {
            "cylindrical_preset": {"_about": NOTE, "port_shape": v("circular"), "port_d_m": v(0.04, "m"), **grain_common},
            "star_stl": {"_about": NOTE, "port_shape": v("star"), "star_points": v(8.0), "star_tip_radius_m": v(0.04, "m"),
                         "star_root_radius_m": v(0.022, "m"), "star_tip_fillet_m": v(0.002, "m"), **grain_common},
        },
        "flight_grain": "star_stl",
        "fire_grain_default": "cylindrical_preset",
        "calibrated": {"_about": NOTE, "values": {"injector_cd": 0.55, "eta_cstar": 0.7, "vapour_cd_scale": 1.0, "wall_coupling": 0.5}},
    }


def cea():
    pc = [2.0e5 * (40.0 ** (i / 5)) for i in range(6)]  # 0.2 .. 8 MPa
    of = [1.0, 2.0, 4.0, 6.0, 7.5, 9.0, 11.0, 14.0]
    h = [14000.0, 17800.0, 21600.0]
    ab = [0.0, 0.25, 0.5]
    fields = {"cstar": [], "gamma": [], "cf_vac": [], "pe_pc": []}
    for p in pc:
        for o in of:
            for hh in h:
                for a in ab:
                    # A smooth made-up surface: c* peaks at 1600 m/s near O/F 7.5, ABS and colder N2O lower it a little.
                    fields["cstar"].append(round(max(900.0, 1600.0 - 12.0 * (o - 7.5) ** 2) - 150.0 * a + 0.02 * (hh - 17800.0) + 10.0 * math.log(p / 1e6), 3))
                    fields["gamma"].append(round(1.2 + 0.004 * abs(o - 7.5), 5))
                    fields["cf_vac"].append(round(2.4 + 0.01 * math.log(p / 1e6), 5))
                    fields["pe_pc"].append(0.03)
    return {"_about": NOTE, "_synthetic": True, "expansion_ratio": 5.0, "pc_pa": pc, "of": of, "h_cal_mol": h,
            "abs_fraction": ab, "fields": fields}


def grain():
    edges = [0.012, 0.019, 0.033, 0.04, 0.046, 0.052]
    return {"_about": NOTE, "_synthetic": True, "r_edges_m": edges, "abs_share": [0.2] * 5}


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    for name, data in (("hybrid_motor.json", spec()), ("sweet_v6_cea.json", cea()), ("sweet_v6_grain.json", grain())):
        (OUT / name).write_text(json.dumps(data, indent=1) + "\n")


if __name__ == "__main__":
    main()
