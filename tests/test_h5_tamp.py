"""The H5 TAMP backup-register model on the real H523 platform in Renode.

Replays the FC ABORT latch's register sequence (FlightComputer26
Core/Src/cold_ref.c backup_access/cold_ref_stop_latch_locked): PWR_DBPCR.DBP,
RCC_APB3ENR.RTCAPBEN, then TAMP BKP31R (cover) and BKP30R ('STOP') at the
non-secure TAMP alias. Checks that writes without DBP or without the bus clock
are ignored, that the latch survives a warm (system/IWDG) reset and that a
power cycle (a new machine: no VBAT on the FC) and a backup-domain reset clear it.
"""
from pathlib import Path
import os
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]

TAMP = 0x44007C00
BKP30R, BKP31R = TAMP + 0x178, TAMP + 0x17C
RCC_APB3ENR, RCC_BDCR = 0x44020CA8, 0x44020CF0
PWR_DBPCR = 0x44020824
RTCAPBEN, DBP, BDRST = 1 << 21, 1, 1 << 16
STOP = 0x53544F50

SCRIPT = f'''mach create "h5-tamp-a"
machine LoadPlatformDescription @/opt/firmware-sim/renode/platforms/stm32h523.repl
cpu IsHalted true
python "b=monitor.Machine.SystemBus; assert b.ReadDoubleWord({RCC_APB3ENR})==0, 'RTCAPBEN resets off'; assert b.ReadDoubleWord({PWR_DBPCR})&{DBP}==0, 'DBP resets off'; b.WriteDoubleWord({RCC_APB3ENR},{RTCAPBEN}); assert b.ReadDoubleWord({BKP30R})==0 and b.ReadDoubleWord({BKP31R})==0, 'cold words are zero'"
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({BKP30R},{STOP}); assert b.ReadDoubleWord({BKP30R})==0, 'write without DBP must be ignored'"
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({PWR_DBPCR},{DBP}); b.WriteDoubleWord({RCC_APB3ENR},0); b.WriteDoubleWord({BKP30R},{STOP}); b.WriteDoubleWord({RCC_APB3ENR},{RTCAPBEN}); assert b.ReadDoubleWord({BKP30R})==0, 'write without RTCAPBEN must be ignored'"
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({PWR_DBPCR},b.ReadDoubleWord({PWR_DBPCR})|{DBP}); b.WriteDoubleWord({RCC_APB3ENR},b.ReadDoubleWord({RCC_APB3ENR})|{RTCAPBEN}); cover=8; cur=b.ReadDoubleWord({BKP31R}); cover=cur if b.ReadDoubleWord({BKP30R})=={STOP} and cur>cover else cover; b.WriteDoubleWord({BKP31R},cover); b.WriteDoubleWord({BKP30R},{STOP}); assert b.ReadDoubleWord({BKP30R})=={STOP} and b.ReadDoubleWord({BKP31R})==8, 'FC latch set'"
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({RCC_APB3ENR},0); assert b.ReadDoubleWord({BKP30R})==0, 'clock-off read is 0'; b.WriteDoubleWord({RCC_APB3ENR},{RTCAPBEN}); assert b.ReadDoubleWord({BKP30R})=={STOP}"
machine Reset
cpu IsHalted true
python "b=monitor.Machine.SystemBus; assert b.ReadDoubleWord({RCC_APB3ENR})==0 and b.ReadDoubleWord({PWR_DBPCR})&{DBP}==0, 'warm reset restores RTCAPBEN=0 DBP=0'; assert b.ReadDoubleWord({BKP30R})==0, 'clock off after reset'; b.WriteDoubleWord({RCC_APB3ENR},{RTCAPBEN}); assert b.ReadDoubleWord({BKP30R})=={STOP} and b.ReadDoubleWord({BKP31R})==8, 'latch survives a warm reset'"
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({BKP30R},0); assert b.ReadDoubleWord({BKP30R})=={STOP}, 'clear without DBP after reset must be ignored'"
echo "H5_TAMP_WARM_RESET_PASS"
mach rem "h5-tamp-a"
mach create "h5-tamp-b"
machine LoadPlatformDescription @/opt/firmware-sim/renode/platforms/stm32h523.repl
cpu IsHalted true
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({RCC_APB3ENR},{RTCAPBEN}); assert b.ReadDoubleWord({BKP30R})==0 and b.ReadDoubleWord({BKP31R})==0, 'power cycle clears the latch'"
python "b=monitor.Machine.SystemBus; b.WriteDoubleWord({PWR_DBPCR},{DBP}); b.WriteDoubleWord({BKP30R},{STOP}); b.WriteDoubleWord({BKP31R},5); b.WriteDoubleWord({PWR_DBPCR},0); b.WriteDoubleWord({RCC_BDCR},{BDRST}); assert b.ReadDoubleWord({BKP30R})=={STOP}, 'DBP protects BDRST'; b.WriteDoubleWord({PWR_DBPCR},{DBP}); b.WriteDoubleWord({RCC_BDCR},{BDRST}); assert b.ReadDoubleWord({BKP30R})==0; b.WriteDoubleWord({BKP30R},{STOP}); assert b.ReadDoubleWord({BKP30R})==0, 'held BDRST blocks writes'; b.WriteDoubleWord({RCC_BDCR},0); assert b.ReadDoubleWord({BKP31R})==0; b.WriteDoubleWord({BKP30R},{STOP}); assert b.ReadDoubleWord({BKP30R})=={STOP}"
echo "H5_TAMP_POWER_CYCLE_BACKUP_RESET_PASS"
quit
'''


class H5TampTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("FIRMWARE_SIM_RENODE_TEST_IMAGE"),
                         "Explicit cached local Renode image required")
    def test_latch_registers_on_real_h523_platform(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            (fixture / "h5-tamp.resc").write_text(SCRIPT)
            command = ["docker", "run", "--rm", "--pull=never", "--network=none",
                       "--cpus=1", "--memory=2g", "--memory-swap=2g", "--pids-limit=128",
                       "--user", f"{os.getuid()}:{os.getgid()}", "--env", "HOME=/tmp",
                       "--mount", f"type=bind,source={fixture},target=/fixture"]
            # The whole tree: the H523 platform includes several peripheral models;
            # compiling them all can pass 1 GiB.
            command.extend(["--mount", f"type=bind,source={ROOT / 'renode'},"
                            "target=/opt/firmware-sim/renode,readonly"])
            command.extend(["--entrypoint", "/opt/renode/renode",
                            os.environ["FIRMWARE_SIM_RENODE_TEST_IMAGE"],
                            "--disable-xwt", "--console", "--execute", "include @/fixture/h5-tamp.resc"])
            result = subprocess.run(command, capture_output=True, text=True, timeout=120)
            output = result.stdout + result.stderr
            self.assertEqual(result.returncode, 0, output)
            self.assertNotIn("There was an error executing command", output)
            self.assertNotIn("non existing peripheral", output)
            self.assertIn("H5_TAMP_WARM_RESET_PASS", output)
            self.assertIn("H5_TAMP_POWER_CYCLE_BACKUP_RESET_PASS", output)


if __name__ == "__main__":
    unittest.main()
