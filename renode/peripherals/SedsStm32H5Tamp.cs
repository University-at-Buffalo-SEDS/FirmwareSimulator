using System;
using Antmicro.Renode.Peripherals.Bus;

namespace Antmicro.Renode.Peripherals.Miscellaneous
{
    // H5 (RM0481) TAMP backup-register subset: BKP0R..BKP31R at 0x100..0x17C.
    // No tamper inputs, monotonic counter, secure/privilege configuration or
    // tamper-triggered erase. RCC_APB3ENR.RTCAPBEN (bit 21) clocks the RTC/TAMP
    // APB interface: with it off, reads return 0 and writes are dropped.
    // PWR_DBPCR.DBP protects writes. RCC_BDCR.BDRST clears the words and holds
    // them in reset until released.
    public sealed class SedsStm32H5Tamp : IDoubleWordPeripheral, IKnownSize
    {
        public SedsStm32H5Tamp(SedsStm32Rcc rcc, SedsStm32Pwr pwr)
        {
            if(rcc == null) throw new ArgumentNullException("rcc");
            if(pwr == null) throw new ArgumentNullException("pwr");
            this.rcc = rcc;
            this.pwr = pwr;
            rcc.H5BackupReset += BackupReset;
        }

        public uint ReadDoubleWord(long offset)
        {
            if(!BusEnabled || BackupResetAsserted || !IsBackupRegister(offset)) return 0;
            return backup[(int)((offset - 0x100) / 4)];
        }

        public void WriteDoubleWord(long offset, uint value)
        {
            if(!BusEnabled || BackupResetAsserted || !pwr.BackupWriteEnabled || !IsBackupRegister(offset)) return;
            backup[(int)((offset - 0x100) / 4)] = value;
        }

        // A system, IWDG or brownout reset is not backup-domain power loss: the
        // words stay while VDD (or VBAT) holds the domain. RCC/PWR reset to
        // RTCAPBEN=0 and DBP=0, so firmware must re-enable both. A VDD loss
        // without VBAT (the FC) is a new instance: every word starts at zero.
        public void Reset() { }
        public long Size { get { return 0x400; } }

        private static bool IsBackupRegister(long offset)
        {
            return offset >= 0x100 && offset <= 0x17C && (offset & 3) == 0;
        }
        private bool BusEnabled { get { return (rcc.ReadDoubleWord(0xA8) & (1u << 21)) != 0; } }
        private bool BackupResetAsserted { get { return (rcc.ReadDoubleWord(0xF0) & (1u << 16)) != 0; } }
        private void BackupReset() { Array.Clear(backup, 0, backup.Length); }
        private readonly SedsStm32Rcc rcc;
        private readonly SedsStm32Pwr pwr;
        private readonly uint[] backup = new uint[32];
    }
}
