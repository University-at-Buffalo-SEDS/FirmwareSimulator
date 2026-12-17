using System;
using System.Collections.Generic;
using Antmicro.Renode.Core;
using Antmicro.Renode.Logging;
using Antmicro.Renode.Peripherals.Bus;

namespace Antmicro.Renode.Peripherals.Miscellaneous
{
    // Placeholder for a peripheral whose behaviour is NOT modelled: registers
    // read back what was written (reset value 0) and the first access is
    // reported as SEDS_NOT_MODELLED with the PC, so a firmware result that
    // depends on this peripheral is visibly not evidence.
    public sealed class SedsRegisterStore : IDoubleWordPeripheral, IWordPeripheral, IBytePeripheral, IKnownSize
    {
        // presets: "offset=value,..." (hex), the values the registers read
        // after reset (e.g. placeholder factory calibration words).
        public SedsRegisterStore(IMachine machine, string name, long size = 0x400, string presets = "")
        {
            this.machine = machine;
            this.name = name;
            this.size = size;
            foreach(var item in presets.Split(new[] { ',' }, StringSplitOptions.RemoveEmptyEntries))
            {
                var kv = item.Split('=');
                this.presets[Convert.ToInt64(kv[0].Trim(), 16)] = Convert.ToUInt32(kv[1].Trim(), 16);
            }
            Reset();
        }
        public long Size { get { return size; } }
        public void Reset()
        {
            registers.Clear();
            foreach(var kv in presets) registers[kv.Key] = kv.Value;
        }
        public uint ReadDoubleWord(long offset)
        {
            Note(offset, false);
            uint value;
            registers.TryGetValue(offset & ~3L, out value);
            return value;
        }
        public void WriteDoubleWord(long offset, uint value)
        {
            Note(offset, true);
            registers[offset & ~3L] = value;
        }
        public ushort ReadWord(long offset) { return (ushort)(ReadDoubleWord(offset) >> (int)(8 * (offset & 2))); }
        public byte ReadByte(long offset) { return (byte)(ReadDoubleWord(offset) >> (int)(8 * (offset & 3))); }
        public void WriteWord(long offset, ushort value) { WriteSub(offset, value, 0xFFFF); }
        public void WriteByte(long offset, byte value) { WriteSub(offset, value, 0xFF); }
        private void WriteSub(long offset, uint value, uint mask)
        {
            var shift = (int)(8 * (offset & 3));
            uint current;
            registers.TryGetValue(offset & ~3L, out current);
            WriteDoubleWord(offset & ~3L, (current & ~(mask << shift)) | ((value & mask) << shift));
        }
        private void Note(long offset, bool write)
        {
            accesses++;
            if(accesses > 1) return;
            uint pc = 0;
            foreach(var cpu in machine.GetSystemBus(this).GetCPUs()) { pc = (uint)cpu.PC.RawValue; break; }
            this.Log(LogLevel.Warning, "SEDS_NOT_MODELLED {0}: first {1} at offset 0x{2:X} pc=0x{3:X8}", name, write ? "write" : "read", offset, pc);
        }
        public ulong GetAccesses() { return accesses; }
        private readonly IMachine machine;
        private readonly string name;
        private readonly long size;
        private readonly Dictionary<long, uint> registers = new Dictionary<long, uint>();
        private readonly Dictionary<long, uint> presets = new Dictionary<long, uint>();
        private ulong accesses;
    }
}
