"""The native SITL NEO-M9N (native/shim/src/sim_gps.c) honours the RF firmware's CFG-VALSET configuration.

RFBoard26 neom9n_config.c sets dynamic model 8 (airborne <4g), CFG-RATE-MEAS 250 ms, CFG-SPIOUTPROT-UBX 1, CFG-MSGOUT-UBX_NAV_PVT_SPI 1 and every
NMEA SPI output to 0, one key per VALSET, then reads UBX NAV-PVT (falling back to NMEA). The model ACKs each frame,
applies the RAM-layer keys, emits NAV-PVT at the measurement rate from the plant's position and velocity, drops the
NMEA sentences switched off, and with no VALSET keeps the GGA + RMC once a second it always sent. Only with fault
gps_air4g_dropout does the fix drop beyond the airborne <4g limits.
"""
import os
import shutil
import struct
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SHIM = ROOT / "native" / "shim"
EPOCH_MS = 1795568400000  # 2026-11-25 01:00:00.000 UTC at virtual 0
BOOT_NS = 5_000_000_000   # the RF node booted at virtual 5 s

# Commands on stdin: "t <ns>" sets node time, "set <csv>" is a plant sample, "x <hex>" clocks those bytes out and
# "r <n>" clocks n idle bytes; both print what came back as hex.
HARNESS = r"""
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
static uint64_t now;
uint64_t sim_now_ns(void) { return now; }
uint64_t sim_local_to_global(uint64_t local) { return 5000000000ull + local; }
int sim_gps_xfer(const char *bus, const uint8_t *tx, uint8_t *rx, uint16_t n);
void sim_gps_set(const char *csv);
static void show(const uint8_t *rx, size_t n) { for (size_t i = 0; i < n; i++) printf("%02x", rx[i]); putchar('\n'); }
int main(void)
{
    static char line[8192]; static uint8_t tx[4096], rx[4096];
    while (fgets(line, sizeof line, stdin)) {
        line[strcspn(line, "\n")] = 0;
        if (!strncmp(line, "t ", 2)) now = strtoull(line + 2, NULL, 10);
        else if (!strncmp(line, "set ", 4)) sim_gps_set(line + 4);
        else if (!strncmp(line, "r ", 2)) { size_t n = strtoul(line + 2, NULL, 10); if (!sim_gps_xfer("SPI2", NULL, rx, (uint16_t)n)) return 2; show(rx, n); }
        else if (!strncmp(line, "x ", 2)) {
            size_t n = strlen(line + 2) / 2;
            for (size_t i = 0; i < n; i++) sscanf(line + 2 + 2 * i, "%2hhx", &tx[i]);
            if (!sim_gps_xfer("SPI2", tx, rx, (uint16_t)n)) return 2; show(rx, n);
        }
    }
    return 0;
}
"""

FIRMWARE_CONFIG = [  # (key, value, size) as RFBoard26 gps_configure_custom sends them
    (0x20110021, 8, 1), (0x30210001, 250, 2), (0x30210002, 1, 2), (0x107A0001, 1, 1), (0x2091000A, 1, 1),
    (0x209100BE, 0, 1), (0x209100AF, 0, 1), (0x209100B9, 0, 1), (0x209100CD, 0, 1), (0x209100C3, 0, 1),
    (0x209100C8, 0, 1), (0x209100B4, 0, 1),
]


def ubx(cls, msg_id, payload):
    body = bytes([cls, msg_id]) + struct.pack("<H", len(payload)) + payload
    a = b = 0
    for byte in body:
        a = (a + byte) & 0xFF
        b = (b + a) & 0xFF
    return b"\xb5\x62" + body + bytes([a, b])


def valset(pairs, layers=0x01):
    payload = bytes([0x01, layers, 0, 0])
    for key, value, size in pairs:
        payload += struct.pack("<I", key) + value.to_bytes(size, "little")
    return ubx(0x06, 0x8A, payload)


def frames(stream):
    """Split the MISO stream into UBX frames and NMEA sentences; idle 0xFF between them. Fails on a splice."""
    out, i = [], 0
    while i < len(stream):
        if stream[i] == 0xFF:
            i += 1
        elif stream[i:i + 2] == b"\xb5\x62":
            length = struct.unpack_from("<H", stream, i + 4)[0]
            frame = stream[i:i + 8 + length]
            if len(frame) != 8 + length or ubx(frame[2], frame[3], frame[6:-2]) != frame:
                raise AssertionError(f"bad UBX frame at {i}: {frame.hex()}")
            out.append(("ubx", frame[2], frame[3], frame[6:-2]))
            i += 8 + length
        elif stream[i:i + 1] == b"$":
            end = stream.index(b"\r\n", i)
            line = stream[i + 1:end].decode()
            body, checksum = line.split("*")
            calc = 0
            for ch in body:
                calc ^= ord(ch)
            if int(checksum, 16) != calc:
                raise AssertionError(f"bad NMEA checksum: {line}")
            out.append(("nmea", body))
            i = end + 2
        else:
            raise AssertionError(f"spliced output at {i}: {stream[i:i + 16].hex()}")
    return out


PVT = struct.Struct("<IHBBBBBBIiBBBBiiiiIIiiiiiIIHB5xiHH")


def pvt(payload):
    assert len(payload) == 92
    names = ("iTOW year month day hour min sec valid tAcc nano fixType flags flags2 numSV lon lat height hMSL hAcc "
             "vAcc velN velE velD gSpeed headMot sAcc headAcc pDOP flags3 headVeh magDec magAcc").split()
    return dict(zip(names, PVT.unpack(payload)))


@unittest.skipUnless(shutil.which("cc"), "a C compiler is required")
class NativeGpsUbx(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        (self.tmp / "main.h").write_text("")
        (self.tmp / "harness.c").write_text(HARNESS)
        (self.tmp / "devices").write_text("gps SPI2\n")
        self.exe = self.tmp / "gps"
        subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-I", str(self.tmp), "-I", str(SHIM / "include"),
                        "-o", str(self.exe), str(SHIM / "src" / "sim_gps.c"), str(self.tmp / "harness.c"), "-lm"],
                       check=True)

    def run_script(self, commands):
        env = dict(os.environ, SIM_DEVICES=str(self.tmp / "devices"), SIM_UTC_EPOCH_MS=str(EPOCH_MS))
        script = "".join(c + "\n" for c in commands)
        out = subprocess.run([str(self.exe)], input=script, env=env, capture_output=True, text=True, check=True)
        return [bytes.fromhex(line) for line in out.stdout.splitlines()]

    @staticmethod
    def configure(commands, pairs=FIRMWARE_CONFIG):
        for pair in pairs:  # one VALSET per key, each followed by a read for its ACK
            commands += ["x " + valset([pair]).hex(), "r 64"]

    def test_default_stream_is_gga_and_rmc_once_a_second(self):
        rx = self.run_script(["t 0", "r 300", "t 12340000000", "set 43.0,-78.78,300.0,0,0,1,12", "r 300",
                              "t 12840000000", "r 300", "t 13340000000", "r 300"])
        self.assertEqual(frames(rx[0]), [("nmea", "GPGGA,010005.00,,,,,0,00,99.99,,,,,,"),
                                         ("nmea", "GPRMC,010005.00,V,,,,,,,251126,,,N")])
        self.assertEqual(frames(rx[1]), [
            ("nmea", "GPGGA,010017.34,4300.00000,N,07846.80000,W,1,12,0.8,300.0,M,-25.0,M,,"),
            ("nmea", "GPRMC,010017.34,A,4300.00000,N,07846.80000,W,0.00,0.0,251126,,,A")])
        self.assertEqual(rx[2], b"\xff" * 300, "nothing new within the second")
        self.assertEqual([f[1][:5] for f in frames(rx[3])], ["GPGGA", "GPRMC"])

    def test_every_ubx_frame_is_acked(self):
        commands = ["t 0", "r 300"]
        self.configure(commands)
        rx = self.run_script(commands)
        acks = frames(b"".join(rx[1:]))  # an ACK starts on the clock that ends its VALSET
        self.assertEqual(acks, [("ubx", 0x05, 0x01, b"\x06\x8a")] * len(FIRMWARE_CONFIG))

    def test_firmware_config_gives_nav_pvt_at_4hz_and_no_nmea(self):
        commands = ["t 0", "r 300"]
        self.configure(commands)
        # 1 km up, climbing at 80 m/s (inside airborne <4g), drifting 3 m/s north and 4 m/s east, coasting at 1 g
        commands += ["t 2000000000", "set 43.0,-78.78,1300.0,5.00,53.1,1,12,3.0,4.0,-80.0,9.81"]
        times = [2_000_000_000, 2_100_000_000, 2_250_000_000, 2_500_000_000, 2_750_000_000]
        for t in times:
            commands += [f"t {t}", "r 300"]
        rx = self.run_script(commands)[-len(times):]
        got = [frames(chunk) for chunk in rx]
        self.assertEqual(got[1], [], "no new epoch 100 ms after one at 250 ms")
        for chunk in (got[0], got[2], got[3], got[4]):
            self.assertEqual([f[:3] for f in chunk], [("ubx", 0x01, 0x07)], "NAV-PVT only, NMEA off")
        first, later = pvt(got[0][0][3]), pvt(got[3][0][3])
        self.assertEqual((first["year"], first["month"], first["day"], first["hour"], first["min"], first["sec"]),
                         (2026, 11, 25, 1, 0, 7))
        self.assertEqual((first["valid"] & 0x07, first["nano"]), (0x07, 0))
        # 2026-11-25 01:00:07 UTC is Wednesday; GPS = UTC + 18 s
        self.assertEqual(first["iTOW"], ((3 * 24 + 1) * 3600 + 7 + 18) * 1000)
        self.assertEqual(later["iTOW"] - first["iTOW"], 500)
        self.assertEqual((later["sec"], later["nano"]), (7, 500_000_000))
        self.assertEqual((first["fixType"], first["flags"] & 1, first["numSV"]), (3, 1, 12))
        self.assertEqual((first["lat"], first["lon"]), (430000000, -787800000))
        self.assertEqual((first["hMSL"], first["height"]), (1_300_000, 1_300_000))
        self.assertEqual((first["velN"], first["velE"], first["velD"], first["gSpeed"]), (3000, 4000, -80000, 5000))
        self.assertEqual((first["hAcc"], first["vAcc"], first["sAcc"]), (2500, 4000, 300))
        self.assertAlmostEqual(first["headMot"] / 1e5, 53.13, places=2)
        # half a second on: the receiver flew the plant sample on by its velocity
        self.assertEqual(later["hMSL"], 1_340_000)
        self.assertAlmostEqual((later["lat"] - first["lat"]) / 1e7 * 111320.0, 1.5, places=2)
        self.assertAlmostEqual((later["lon"] - first["lon"]) / 1e7 * 111320.0 * 0.7313537, 2.0, places=2)

    def test_gps_no_fix_reports_fix_type_0(self):
        commands = ["t 0", "r 300"]
        self.configure(commands)
        commands += ["t 2000000000", "set 43.0,-78.78,300.0,0,0,0,12", "r 300"]
        (kind, cls, msg_id, payload), = frames(self.run_script(commands)[-1])
        fields = pvt(payload)
        self.assertEqual((cls, msg_id, fields["fixType"], fields["flags"] & 1), (0x01, 0x07, 0, 0))
        self.assertEqual((fields["year"], fields["valid"] & 0x03), (2026, 0x03), "time stays valid without a fix")

    def boost_fix_types(self, dropout):
        commands = ["t 0", "r 300"]
        self.configure(commands)
        flag = "," + str(dropout)
        samples = {  # node time (s): plant sample (accel in m/s^2, 4 g = 39.2), then the gps_air4g_dropout flag
            1: "43.0,-78.78,300.0,0,0,1,12,0,0,0,0" + flag,         # on the pad: fix
            2: "43.0,-78.78,350.0,0,0,1,12,0,0,-60,60" + flag,      # boost at 6 g
            3: "43.0,-78.78,500.0,0,0,1,12,0,0,-150,20" + flag,     # under 4 g but climbing at 150 m/s
            4: "43.0,-78.78,620.0,0,0,1,12,0,0,-90,9.8" + flag,     # back within the limits: reacquire 2 s on
        }
        reads = [1.0, 2.0, 3.0, 4.0, 5.0, 5.75, 6.0, 6.25]
        for t in reads:
            ns = int(t * 1e9)
            commands.append(f"t {ns}")
            if t in samples:
                commands.append("set " + samples[t])
            commands.append("r 300")
        rx = self.run_script(commands)[-len(reads):]
        fixes = []
        for chunk in rx:
            (kind, cls, msg_id, payload), = frames(chunk)
            fields = pvt(payload)
            self.assertEqual(fields["flags"] & 1, 1 if fields["fixType"] == 3 else 0)
            fixes.append(fields["fixType"])
        return fixes

    def test_fix_kept_through_boost_by_default(self):
        self.assertEqual(self.boost_fix_types(0), [3] * 8, "no fault: a fix at 6 g and 150 m/s")

    def test_air4g_dropout_fault_drops_the_fix_during_boost_and_reacquires(self):
        self.assertEqual(self.boost_fix_types(1), [3, 0, 0, 0, 0, 0, 3, 3])

    def test_clearing_the_fault_reacquires(self):
        commands = ["t 0", "r 300"]
        self.configure(commands)
        boost = "43.0,-78.78,350.0,0,0,1,12,0,0,-60,60,"
        commands += ["t 1000000000", "set " + boost + "1", "r 300", "t 2000000000", "set " + boost + "0", "r 300",
                     "t 4000000000", "r 300"]
        fixes = [pvt(frames(chunk)[0][3])["fixType"] for chunk in self.run_script(commands)[-3:]]
        self.assertEqual(fixes, [0, 0, 3])

    def test_dynamic_limits_reach_nmea_and_apply_only_to_airborne_4g(self):
        boost = "43.0,-78.78,350.0,0,0,1,12,0,0,-60,60,1"
        airborne = ["t 0", "r 300", "x " + valset([(0x20110021, 8, 1)]).hex(), "r 64",
                    "t 1000000000", "set " + boost, "r 300"]
        self.assertEqual([f[1].split(",")[6 if f[1].startswith("GPGGA") else 2] for f in frames(self.run_script(airborne)[-1])],
                         ["0", "V"], "GGA quality 0 and RMC void during boost")
        portable = ["t 0", "r 300", "t 1000000000", "set " + boost, "r 300"]
        self.assertEqual([f[1].split(",")[6 if f[1].startswith("GPGGA") else 2] for f in frames(self.run_script(portable)[-1])],
                         ["1", "A"], "no dynamic model configured: the fault has no effect")

    def test_velocity_derived_without_plant_velocity(self):
        commands = ["t 0", "r 300"]
        self.configure(commands, [(0x2091000A, 1, 1)])  # NAV-PVT on, NMEA still on, 1 Hz
        commands += ["t 1000000000", "set 43.0,-78.78,300.0,10.00,90.0,1,12", "r 400",
                     "t 2000000000", "set 43.0,-78.78,350.0,10.00,90.0,1,12", "r 400"]
        got = frames(self.run_script(commands)[-1])
        self.assertEqual([f[0] if f[0] == "ubx" else f[1][:5] for f in got], ["ubx", "GPGGA", "GPRMC"])
        fields = pvt(got[0][3])
        self.assertEqual((fields["velN"], fields["velE"], fields["velD"]), (0, 10000, -50000))

    def test_single_nmea_output_off_and_multi_key_valset(self):
        commands = ["t 0", "r 300", "x " + valset([(0x209100BE, 0, 1), (0x30210001, 500, 2)]).hex(), "r 64",
                    "t 1000000000", "set 43.0,-78.78,300.0,0,0,1,12", "r 300", "t 1500000000", "r 300"]
        rx = self.run_script(commands)
        for chunk in rx[-2:]:
            self.assertEqual([f[1][:5] for f in frames(chunk)], ["GPRMC"], "GGA off, RMC at 500 ms")

    def test_non_ram_or_corrupt_valset_changes_nothing(self):
        corrupt = bytearray(valset([(0x209100AF, 0, 1)]))
        corrupt[-1] ^= 0xFF
        commands = ["t 0", "r 300", "x " + valset([(0x209100BE, 0, 1)], layers=0x04).hex(), "r 64",
                    "x " + corrupt.hex(), "r 64", "t 1000000000", "r 300"]
        self.assertEqual([f[1][:5] for f in frames(self.run_script(commands)[-1])], ["GPGGA", "GPRMC"])

    def test_stalled_host_keeps_one_whole_batch(self):
        commands = ["t 0", "r 300"]
        self.configure(commands, [(0x2091000A, 1, 1), (0x30210001, 250, 2)])
        commands += ["t 1000000000", "set 43.0,-78.78,300.0,0,0,1,12", "r 37"]  # a partial read, then a stall
        commands += [f"t {1000000000 + k * 250000000}" for k in range(1, 9)]
        commands += ["r 2000", "r 2000", "r 2000"]
        rx = self.run_script(commands)
        names = lambda got: [f[0] if f[0] == "ubx" else f[1][:5] for f in got]
        self.assertEqual(names(frames(rx[-4] + rx[-3])), ["ubx", "GPGGA", "GPRMC"], "the pending batch finishes whole")
        self.assertEqual(names(frames(rx[-2])), ["ubx", "GPGGA", "GPRMC"], "then one new epoch, not the missed eight")
        self.assertEqual(frames(rx[-1]), [])


if __name__ == "__main__":
    unittest.main()
