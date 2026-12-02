using Antmicro.Renode.Core;
using Antmicro.Renode.Peripherals.Bus;
namespace Antmicro.Renode.Peripherals.Timers
{
    // Preserve the STM32 base timer/counter/interrupt implementation. Its MMS
    // field is only tagged upstream; ADC TRGO requests need its stored value.
    //
    // Upstream STM32_Timer also treats any EGR write as an update event: a
    // CCxG-only write (RM0456 TIMx_EGR, "capture/compare x generation") reset
    // CNT to 0 instead of setting CCxIF. A firmware that forces a due compare
    // with CC2G then saw its free-running counter jump back, and every compare
    // already programmed ahead stopped matching until the counter climbed back
    // up to it (seconds). Here CCxG sets CCxIF (and raises the interrupt when
    // CCxIE is set) without touching the counter; only UG reaches the timer.
    public sealed class SedsStm32TriggerTimer : IDoubleWordPeripheral, IKnownSize
    {
        public SedsStm32TriggerTimer(IMachine machine, uint frequency = 170000000, uint initialLimit = 0xffff)
        {
            timer = new STM32_Timer(machine, frequency: frequency, initialLimit: initialLimit);
            IRQ = new GPIO();
            timer.IRQ.AddStateChangedHook(state => { timerIrq = state; UpdateInterrupt(); });
        }
        public uint ReadDoubleWord(long offset)
        {
            var value = timer.ReadDoubleWord(offset);
            if(offset == ControlRegister2) value |= masterMode;
            if(offset == StatusRegister) value |= forcedCompare;
            return value;
        }
        public void WriteDoubleWord(long offset, uint value)
        {
            if(offset == ControlRegister2) { masterMode = value & 0x70; value &= ~0x70u; }
            if(offset == EventGenerationRegister)
            {
                forcedCompare |= value & CompareFlags;
                // Only the update event (UG) reaches the upstream model.
                if((value & 1u) != 0) timer.WriteDoubleWord(offset, 1u);
                UpdateInterrupt();
                return;
            }
            // SR flags are rc_w0: a 0 clears, a 1 leaves the flag unchanged.
            if(offset == StatusRegister) forcedCompare &= value;
            timer.WriteDoubleWord(offset, value);
            if(offset == StatusRegister || offset == InterruptEnableRegister) UpdateInterrupt();
        }
        public void Reset() { masterMode = 0; forcedCompare = 0; timer.Reset(); UpdateInterrupt(); }
        public GPIO IRQ { get; private set; }
        public long Size { get { return timer.Size; } }

        private void UpdateInterrupt()
        {
            var enabled = timer.ReadDoubleWord(InterruptEnableRegister) & CompareFlags;
            IRQ.Set(timerIrq || (forcedCompare & enabled) != 0);
        }

        private const long ControlRegister2 = 0x04;
        private const long InterruptEnableRegister = 0x0c;
        private const long StatusRegister = 0x10;
        private const long EventGenerationRegister = 0x14;
        private const uint CompareFlags = 0x1e; // CC1..CC4 (G/IF/IE share bits 1-4)
        private uint masterMode;
        private uint forcedCompare;
        private bool timerIrq;
        private readonly STM32_Timer timer;
    }
}
