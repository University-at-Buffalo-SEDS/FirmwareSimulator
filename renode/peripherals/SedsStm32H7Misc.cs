using System;
using Antmicro.Renode.Core;
using Antmicro.Renode.Logging;
using Antmicro.Renode.Peripherals.Bus;

namespace Antmicro.Renode.Peripherals.Miscellaneous
{
    // STM32H7 RNG, RM0468 ch. 36 (registers 36.7): CR (RNGEN bit 2, IE 3, CED 5,
    // CONDRST 30 and the CONFIG fields), SR (DRDY 0, CECS 1, SECS 2, CEIS 5,
    // SEIS 6), DR. A new word is ready whenever RNGEN=1 (no 216-cycle
    // generation delay, no entropy health tests, no interrupts). The numbers
    // are a deterministic xorshift sequence, NOT random.
    public sealed class SedsStm32Rng : IDoubleWordPeripheral, IKnownSize
    {
        public SedsStm32Rng() { Reset(); }
        public long Size { get { return 0x400; } }
        public void Reset() { cr = 0; state = 0x2545F491u; }
        public uint ReadDoubleWord(long offset)
        {
            switch(offset)
            {
            case 0x00: return cr;
            case 0x04: return (cr & 4u) != 0 && (cr & (1u << 30)) == 0 ? 1u : 0u;
            case 0x08:
                if((cr & 4u) == 0) return 0;
                state ^= state << 13; state ^= state >> 17; state ^= state << 5;
                words++;
                return state;
            default: return 0;
            }
        }
        public void WriteDoubleWord(long offset, uint value)
        {
            if(offset == 0x00)
            {
                if((value & 8u) != 0) this.Log(LogLevel.Warning, "SEDS_NOT_MODELLED RNG: interrupts");
                cr = value;
            }
        }
        public ulong GetWords() { return words; }
        private uint cr, state;
        private ulong words;
    }

    // STM32H7 RTC initialization handshake, RM0468 ch. 50 (registers 50.6):
    // ISR (0x0C) INIT (7) -> INITF (6) at once, RSF (5) reads 1 (shadow
    // registers synchronised), INITS (4) once the year is set. The calendar
    // does NOT run (TR/DR read what was written), and wake-up, alarms,
    // timestamp, tamper and backup-domain protection are NOT modelled.
    public sealed class SedsStm32H7Rtc : IDoubleWordPeripheral, IKnownSize
    {
        public SedsStm32H7Rtc(IMachine machine) { this.machine = machine; Reset(); }
        public long Size { get { return 0x400; } }
        public void Reset() { Array.Clear(regs, 0, regs.Length); regs[0x10 / 4] = 0x007F00FF; }
        public uint ReadDoubleWord(long offset)
        {
            if(offset < 0 || offset >= 0x400) return 0;
            var v = regs[offset / 4];
            if(offset == 0x0C)
            {
                v &= ~0x70u;
                if((v & 0x80u) != 0) v |= 0x40u;
                v |= 0x20u;
                if((regs[0x04 / 4] & 0x00FF0000u) != 0) v |= 0x10u;
            }
            return v;
        }
        public void WriteDoubleWord(long offset, uint value)
        {
            if(offset < 0 || offset >= 0x400) return;
            if(!noted) { noted = true; this.Log(LogLevel.Warning, "SEDS_NOT_MODELLED RTC: calendar does not run; init handshake only"); }
            regs[offset / 4] = value;
        }
        private readonly IMachine machine;
        private readonly uint[] regs = new uint[0x100];
        private bool noted;
    }
}
