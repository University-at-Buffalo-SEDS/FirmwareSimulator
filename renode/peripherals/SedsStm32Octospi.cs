using System;
using System.Collections.Generic;
using System.Linq;
using Antmicro.Renode.Core;
using Antmicro.Renode.Logging;
using Antmicro.Renode.Peripherals.Bus;
using Antmicro.Renode.Peripherals.CPU;
using Antmicro.Renode.Peripherals.Memory;
using Antmicro.Renode.Time;

// STM32H72x/73x OCTOSPI + OCTOSPIM with HyperBus memories (HyperFlash, HyperRAM).
//
// Register behaviour follows ST RM0468 Rev 3, chapter 25 (OCTOSPI) and
// chapter 26 (OCTOSPIM). Device behaviour follows the Infineon S26HL512T
// datasheet 002-12337 Rev. AD and the HyperBus HyperRAM register convention.
// Section numbers are cited beside each behaviour. Behaviour that is not
// modelled is reported in the log with the prefix SEDS_NOT_MODELLED, and
// firmware actions that would fail or damage hardware use SEDS_ERROR.
//
// Execution in place: the memory array of each device is a Renode MappedMemory
// that is registered on the system bus only while the controller is in
// memory-mapped mode (FMODE=11, EN=1) and the device answers array reads.
// Otherwise an error window covers the region: data reads are logged as AXI
// errors (RM0468 25.4.16) and instruction fetches stop the CPU.
namespace Antmicro.Renode.Peripherals.Miscellaneous
{
    public struct SedsHyperBusTiming
    {
        public uint AccessClocks;      // OCTOSPI_HLCR.TACC
        public bool FixedLatency;      // OCTOSPI_HLCR.LM
        public bool WriteZeroLatency;  // OCTOSPI_HLCR.WZL
        public double ClockHz;         // HyperBus CK
    }

    public interface ISedsHyperBusDevice
    {
        string DeviceName { get; }
        ulong SizeBytes { get; }
        MappedMemory Array { get; }
        // True while plain array reads return the memory contents, so the
        // array can be mapped for execution.
        bool ArrayReadable { get; }
        // Writes in memory-mapped mode go to the array (RAM) instead of the
        // command interface (flash).
        bool MappedWritesAreData { get; }
        void Write(bool registerSpace, ulong wordAddress, byte[] data, SedsHyperBusTiming timing);
        byte[] Read(bool registerSpace, ulong wordAddress, int length, SedsHyperBusTiming timing);
        // Read of the window while the array is not readable (EA, ASO, ...).
        byte ReadUnmapped(ulong byteOffset);
        void CheckMappedTiming(SedsHyperBusTiming timing);
        // 25.4.6 REFRESH (DCR4) in clocks and the bus clock, for RAM devices.
        void CheckRefresh(uint refreshClocks, double clockHz);
        event Action ReadabilityChanged;
        void DeviceReset();
    }

    public sealed class SedsStm32Octospi : IDoubleWordPeripheral, IWordPeripheral, IBytePeripheral, IKnownSize
    {
        public SedsStm32Octospi(IMachine machine, ulong mappedBase, IDoubleWordPeripheral rcc = null,
            int instance = 1, uint hseHz = 25000000)
        {
            this.machine = machine;
            this.mappedBase = mappedBase;
            this.rcc = rcc;
            this.instance = instance;
            this.hseHz = hseHz;
            Reset();
        }

        public void AttachDevice(ISedsHyperBusDevice device)
        {
            this.device = device;
            device.ReadabilityChanged += UpdateWindow;
            UpdateWindow();
        }

        public long Size { get { return 0x400; } }

        public void Reset()
        {
            cr = dcr1 = dcr2 = dcr3 = dcr4 = dlr = ar = 0;
            psmkr = psmar = pir = ccr = tcr = ir = abr = lptr = 0;
            wpccr = wptcr = wpir = wpabr = wccr = wtcr = wir = wabr = hlcr = 0;
            tcf = tef = smf = tof = busy = false;
            mappedAccessSeen = false;
            fifo.Clear();
            pendingWrite = null;
            readRemaining = 0;
            UpdateWindow();
        }

        // --------------------------------------------------------------- bus

        public uint ReadDoubleWord(long offset)
        {
            switch(offset)
            {
            case 0x000: return cr & ~CrAbort; // ABORT always reads 0 (RM0468 25.7.1)
            case 0x008: return dcr1;
            case 0x00C: return dcr2;
            case 0x010: return dcr3;
            case 0x014: return dcr4;
            case 0x020: return Status();
            case 0x024: return 0; // FCR is write-only
            case 0x040: return dlr;
            case 0x048: return ar;
            case 0x050: return ReadData(4);
            case 0x080: return psmkr;
            case 0x088: return psmar;
            case 0x090: return pir;
            case 0x100: return ccr;
            case 0x108: return tcr;
            case 0x110: return ir;
            case 0x120: return abr;
            case 0x130: return lptr;
            case 0x140: return wpccr;
            case 0x148: return wptcr;
            case 0x150: return wpir;
            case 0x160: return wpabr;
            case 0x180: return wccr;
            case 0x188: return wtcr;
            case 0x190: return wir;
            case 0x1A0: return wabr;
            case 0x200: return hlcr;
            default:
                this.Log(LogLevel.Warning, "OCTOSPI{0}: read of reserved offset 0x{1:X}", instance, offset);
                return 0;
            }
        }

        public void WriteDoubleWord(long offset, uint value)
        {
            if(offset == 0x050) { WriteData(value, 4); return; }
            if(offset == 0x024) { ClearFlags(value); return; }
            if(offset == 0x000) { WriteControl(value); return; }
            // RM0468 25.4.14 (memory-mapped configuration): any register write
            // while BUSY=1 has no effect and is not signalled with an error.
            if(busy)
            {
                ignoredWrites++;
                this.Log(LogLevel.Warning, "SEDS_OCTOSPI{0}_WRITE_IGNORED_BUSY offset=0x{1:X} value=0x{2:X8} pc=0x{3:X8}",
                    instance, offset, value, Pc());
                return;
            }
            switch(offset)
            {
            case 0x008: dcr1 = value & 0x071F3F0Bu; UpdateWindow(); break;
            case 0x00C: dcr2 = value & 0x000700FFu; break;
            case 0x010: dcr3 = value & 0x001F00FFu; break;
            case 0x014: dcr4 = value; break;
            case 0x040: dlr = value; break;
            case 0x048: ar = value; if(Mode == 1) StartIndirectRead(); break; // 25.4.8 / 25.4.15
            case 0x080: psmkr = value; break;
            case 0x088: psmar = value; break;
            case 0x090: pir = value & 0xFFFF; break;
            case 0x100: ccr = value; break;
            case 0x108: tcr = value & 0x4000001Fu; break;
            case 0x110:
                ir = value;
                // 25.4.8: a write to IR also starts a HyperBus indirect transfer.
                if(Mode == 1) StartIndirectRead();
                break;
            case 0x120: abr = value; break;
            case 0x130: lptr = value & 0xFFFF; break;
            case 0x140: wpccr = value; break;
            case 0x148: wptcr = value; break;
            case 0x150: wpir = value; break;
            case 0x160: wpabr = value; break;
            case 0x180: wccr = value; break;
            case 0x188: wtcr = value; break;
            case 0x190: wir = value; break;
            case 0x1A0: wabr = value; break;
            case 0x200: hlcr = value & 0x00FFFF03u; break;
            default:
                this.Log(LogLevel.Warning, "OCTOSPI{0}: write of reserved offset 0x{1:X}", instance, offset);
                break;
            }
        }

        // 25.4.8: byte/half-word accesses to DR use its least significant bits.
        public ushort ReadWord(long offset)
        {
            if(offset == 0x050) return (ushort)ReadData(2);
            return (ushort)(ReadDoubleWord(offset & ~3L) >> (int)(8 * (offset & 3)));
        }
        public void WriteWord(long offset, ushort value)
        {
            if(offset == 0x050) { WriteData(value, 2); return; }
            WriteSubword(offset, value, 0xFFFF);
        }
        public byte ReadByte(long offset)
        {
            if(offset == 0x050) return (byte)ReadData(1);
            return (byte)(ReadDoubleWord(offset & ~3L) >> (int)(8 * (offset & 3)));
        }
        public void WriteByte(long offset, byte value)
        {
            if(offset == 0x050) { WriteData(value, 1); return; }
            WriteSubword(offset, value, 0xFF);
        }

        private void WriteSubword(long offset, uint value, uint mask)
        {
            var shift = (int)(8 * (offset & 3));
            var aligned = offset & ~3L;
            var current = aligned == 0x024 ? 0u : ReadDoubleWord(aligned);
            WriteDoubleWord(aligned, (current & ~(mask << shift)) | ((value & mask) << shift));
        }

        // ------------------------------------------------------------ control

        private void WriteControl(uint value)
        {
            var wasEnabled = (cr & CrEn) != 0;
            if((value & CrAbort) != 0)
            {
                Abort();
            }
            if(busy)
            {
                // 25.7.1: CR can be modified only when BUSY=0. ABORT above ends
                // the operation; EN can always be cleared (25.4.17/25.7.1 EN note).
                if((value & CrEn) == 0 && wasEnabled)
                {
                    cr &= ~CrEn;
                    busy = false;
                    mappedAccessSeen = false;
                    fifo.Clear();
                    UpdateWindow();
                }
                else if((value & ~(CrAbort | CrEn)) != (cr & ~(CrAbort | CrEn)))
                {
                    ignoredWrites++;
                    this.Log(LogLevel.Warning, "SEDS_OCTOSPI{0}_WRITE_IGNORED_BUSY offset=0x0 value=0x{1:X8} pc=0x{2:X8}",
                        instance, value, Pc());
                }
                return;
            }
            var oldMode = Mode;
            cr = value & 0x30DF1FCDu;
            if(Mode != oldMode)
            {
                // A mode change discards an unstarted indirect write.
                pendingWrite = null;
                fifo.Clear();
                readRemaining = 0;
            }
            if(Mode == 2)
            {
                this.Log(LogLevel.Error, "SEDS_NOT_MODELLED OCTOSPI{0}: automatic status-polling mode (25.4.9)", instance);
            }
            if((cr & CrDmaEn) != 0)
            {
                this.Log(LogLevel.Error, "SEDS_NOT_MODELLED OCTOSPI{0}: DMA requests (DMAEN, 25.4.12)", instance);
            }
            if(Mode == 3 && (cr & CrEn) != 0 && (oldMode != 3 || !wasEnabled))
            {
                CheckMemoryMappedConfiguration();
            }
            // 25.4.10: BUSY rises on the first memory-mapped access, not on entry;
            // the first-access window (UpdateWindow) catches that access.
            UpdateWindow();
        }

        private void Abort()
        {
            // 25.4.17: abort completes, BUSY and ABORT clear, FIFO is flushed;
            // 25.7.6: TCF is set when the transfer has been aborted.
            if(pendingWrite != null && pendingWrite.Count > 0)
            {
                this.Log(LogLevel.Warning, "OCTOSPI{0}: indirect write of {1} bytes aborted before completion", instance, pendingWrite.Count);
            }
            busy = false;
            mappedAccessSeen = false;
            fifo.Clear();
            pendingWrite = null;
            readRemaining = 0;
            tcf = true;
            aborts++;
            UpdateWindow();
        }

        private void ClearFlags(uint value)
        {
            if((value & 1) != 0) tef = false;
            if((value & 2) != 0) tcf = false;
            if((value & 8) != 0) smf = false;
            if((value & 16) != 0) tof = false;
        }

        private uint Status()
        {
            var level = (uint)Math.Min(32, fifo.Count);
            uint sr = level << 8;
            if(busy) sr |= 1u << 5;
            if(tof) sr |= 1u << 4;
            if(smf) sr |= 1u << 3;
            if(Fthres()) sr |= 1u << 2;
            if(tcf) sr |= 1u << 1;
            if(tef) sr |= 1u;
            return sr;
        }

        private bool Fthres()
        {
            var threshold = (int)((cr >> 8) & 0x1F) + 1;
            if(Mode == 0) return busy || pendingWrite != null ? 32 - fifo.Count >= threshold : false;
            if(Mode == 1) return fifo.Count >= threshold || (fifo.Count > 0 && readRemaining == 0);
            return false;
        }

        // ------------------------------------------------------- indirect mode

        private bool HyperBusSelected
        {
            get { var m = (dcr1 >> 24) & 7; return m == 4 || m == 5; }
        }
        private bool RegisterSpace { get { return ((dcr1 >> 24) & 7) == 5; } }
        private int Mode { get { return (int)((cr >> 28) & 3); } }
        private ulong DeviceBytes { get { return 1UL << (int)(((dcr1 >> 16) & 0x1F) + 1); } }

        private void WriteData(uint value, int width)
        {
            if(Mode == 3)
            {
                return; // 25.4.10: any access to DR in memory-mapped mode returns zero / is ignored
            }
            if(Mode != 0)
            {
                this.Log(LogLevel.Warning, "OCTOSPI{0}: DR write in read mode ignored", instance);
                return;
            }
            if(!Ready("indirect write")) return;
            if(pendingWrite == null)
            {
                // 25.4.8/25.4.15: in indirect-write mode the transfer starts with the
                // first write to DR.
                if(!CheckIndirectAddress()) return;
                pendingWrite = new List<byte>();
                busy = true;
            }
            for(var i = 0; i < width; i++) pendingWrite.Add((byte)(value >> (8 * i)));
            var length = (long)dlr + 1;
            if(pendingWrite.Count >= length)
            {
                // Extra bytes beyond DL are flushed at the end (25.4.8).
                var data = pendingWrite.Take((int)length).ToArray();
                pendingWrite = null;
                device.Write(RegisterSpace, ar >> 1, data, Timing(true));
                indirectWrites++;
                busy = false;
                tcf = true;
            }
        }

        private void StartIndirectRead()
        {
            if(!Ready("indirect read")) return;
            if(!CheckIndirectAddress()) return;
            fifo.Clear();
            var length = dlr == 0xFFFFFFFFu ? (long)DeviceBytes - ar : (long)dlr + 1;
            if(length > 0x100000)
            {
                this.Log(LogLevel.Error, "SEDS_NOT_MODELLED OCTOSPI{0}: indirect read of {1} bytes (model limit 1 MiB)", instance, length);
                length = 0x100000;
            }
            var data = device.Read(RegisterSpace, ar >> 1, (int)length, Timing(false));
            foreach(var b in data) fifo.Enqueue(b);
            readRemaining = 0; // all data has been received from the device
            indirectReads++;
            busy = fifo.Count > 0;
            tcf = true;        // 25.7.6: programmed number of data transferred
        }

        private uint ReadData(int width)
        {
            if(Mode == 3) return 0; // 25.4.10
            uint value = 0;
            for(var i = 0; i < width; i++)
            {
                if(fifo.Count == 0)
                {
                    this.Log(LogLevel.Warning, "OCTOSPI{0}: DR read with empty FIFO", instance);
                    break;
                }
                value |= (uint)fifo.Dequeue() << (8 * i);
            }
            if(fifo.Count == 0 && Mode == 1) busy = false; // 25.4.17
            return value;
        }

        private bool Ready(string what)
        {
            if(device == null)
            {
                this.Log(LogLevel.Error, "SEDS_ERROR OCTOSPI{0}: {1} with no device on the port", instance, what);
                return false;
            }
            if((cr & CrEn) == 0)
            {
                this.Log(LogLevel.Error, "SEDS_ERROR OCTOSPI{0}: {1} while EN=0 pc=0x{2:X8}", instance, what, Pc());
                return false;
            }
            if(!HyperBusSelected)
            {
                this.Log(LogLevel.Error, "SEDS_NOT_MODELLED OCTOSPI{0}: regular-command protocol (MTYP={1}) for {2}",
                    instance, (dcr1 >> 24) & 7, what);
                return false;
            }
            CheckHyperBusFrame(ccr, "CCR");
            if(Mode == 0) CheckHyperBusFrame(wccr, "WCCR");
            if(manager != null && !manager.PortConfiguredFor(instance))
            {
                this.Log(LogLevel.Error, "SEDS_ERROR OCTOSPI{0}: {1} but OCTOSPIM does not route this controller to a port (RM0468 26.3)",
                    instance, what);
            }
            CheckClock();
            return true;
        }

        private bool CheckIndirectAddress()
        {
            // 25.4.16: TEF when AR (+DL) exceeds DEVSIZE; 25.7.9: AR must be even in HyperBus.
            var length = dlr == 0xFFFFFFFFu ? 0UL : (ulong)dlr + 1;
            if((ar & 1) != 0)
            {
                this.Log(LogLevel.Error, "SEDS_ERROR OCTOSPI{0}: odd HyperBus address 0x{1:X} (RM0468 25.7.9)", instance, ar);
            }
            if(ar >= DeviceBytes || ar + length > DeviceBytes)
            {
                tef = true;
                this.Log(LogLevel.Warning, "OCTOSPI{0}: TEF, address 0x{1:X}+{2} beyond DEVSIZE", instance, ar, length);
                return false;
            }
            return true;
        }

        private void CheckHyperBusFrame(uint frame, string name)
        {
            // 25.4.13: HyperBus memory mode requires 8-data-bit DTR transfers; the
            // driver-visible requirement is DMODE=100 with DDTR (and DQSE for RWDS).
            var dmode = (frame >> 24) & 7;
            var ddtr = (frame & (1u << 27)) != 0;
            if(dmode != 4 || !ddtr)
            {
                if(!warnedFrame.Contains(name))
                {
                    warnedFrame.Add(name);
                    this.Log(LogLevel.Warning, "OCTOSPI{0}: {1}=0x{2:X8} is not an 8-line DTR data phase as HyperBus requires (25.4.13)",
                        instance, name, frame);
                }
            }
        }

        private SedsHyperBusTiming Timing(bool write)
        {
            return new SedsHyperBusTiming
            {
                AccessClocks = (hlcr >> 8) & 0xFF,
                FixedLatency = (hlcr & 1) != 0,
                WriteZeroLatency = (hlcr & 2) != 0,
                ClockHz = BusClockHz(),
            };
        }

        // --------------------------------------------------- memory-mapped mode

        private void CheckMemoryMappedConfiguration()
        {
            if(device == null) return;
            if(!HyperBusSelected)
            {
                this.Log(LogLevel.Error, "SEDS_NOT_MODELLED OCTOSPI{0}: memory-mapped regular-command protocol", instance);
                return;
            }
            if(RegisterSpace)
            {
                this.Log(LogLevel.Error, "SEDS_NOT_MODELLED OCTOSPI{0}: memory-mapped register space (MTYP=101)", instance);
            }
            CheckHyperBusFrame(ccr, "CCR");
            CheckHyperBusFrame(wccr, "WCCR");
            if((wccr & (1u << 29)) == 0 && device.MappedWritesAreData)
            {
                // 25.4.16: memory-mapped write with DQSE=0 in WCCR is an AXI error.
                this.Log(LogLevel.Error, "SEDS_ERROR OCTOSPI{0}: memory-mapped writes would fail, WCCR.DQSE=0 (RM0468 25.4.16)", instance);
            }
            if(DeviceBytes < device.SizeBytes)
            {
                this.Log(LogLevel.Error, "SEDS_ERROR OCTOSPI{0}: DEVSIZE covers 0x{1:X} bytes, device has 0x{2:X}: upper part gives AXI errors (25.4.16)",
                    instance, DeviceBytes, device.SizeBytes);
            }
            else if(DeviceBytes > device.SizeBytes && !warnedDevsize)
            {
                warnedDevsize = true;
                this.Log(LogLevel.Warning, "SEDS_FINDING OCTOSPI{0}: DEVSIZE={1} declares 0x{2:X} bytes but the device has 0x{3:X}; accesses above alias instead of faulting (RM0468 25.7.2: bytes = 2^(DEVSIZE+1))",
                    instance, (dcr1 >> 16) & 0x1F, DeviceBytes, device.SizeBytes);
            }
            device.CheckMappedTiming(Timing(false));
            // 25.4.6: REFRESH (DCR4) bounds the transaction length so a HyperRAM
            // can refresh; CSBOUND (DCR3) also releases NCS.
            device.CheckRefresh(dcr4, BusClockHz());
            CheckClock();
        }

        private void UpdateWindow()
        {
            if(device == null) return;
            var sysbus = machine.GetSystemBus(this);
            var mapped = Mode == 3 && (cr & CrEn) != 0 && HyperBusSelected && !RegisterSpace && device.ArrayReadable;
            // Until the first memory-mapped access the window is a forwarding
            // peripheral that sets BUSY (25.4.10); after it, the array itself is
            // mapped so the CPU can fetch code from it.
            var want = !mapped ? WindowKind.Error : mappedAccessSeen ? WindowKind.Array : WindowKind.FirstAccess;
            if(want == windowKind && windowInitialised) return;
            if(!aliasRegistered)
            {
                // Renode drops a MappedMemory's content when its last bus
                // registration goes away, so each array also stays registered
                // at an alias in the reserved 0xA0000000-0xBFFFFFFF range
                // (RM0468 Table 6). Simulator artefact: on hardware an access
                // there faults.
                var alias = 0xA0000000UL + (ulong)(instance - 1) * 0x10000000UL;
                sysbus.Register(device.Array, new BusRangeRegistration(alias, (ulong)device.Array.Size));
                aliasRegistered = true;
            }
            if(windowInitialised)
            {
                // Only the registration point is removed: Unregister(peripheral)
                // takes the array out of the machine and its content is lost.
                sysbus.UnregisterFromAddress(mappedBase);
            }
            if(errorWindow == null) errorWindow = new SedsOctospiErrorWindow(this, (long)WindowBytes);
            if(firstAccessWindow == null) firstAccessWindow = new SedsOctospiFirstAccessWindow(this, (long)WindowBytes);
            if(want == WindowKind.Array)
                sysbus.Register(device.Array, new BusRangeRegistration(mappedBase, (ulong)device.Array.Size));
            else if(want == WindowKind.FirstAccess)
                sysbus.Register(firstAccessWindow, new BusRangeRegistration(mappedBase, (ulong)firstAccessWindow.Size));
            else
                sysbus.Register(errorWindow, new BusRangeRegistration(mappedBase, (ulong)errorWindow.Size));
            windowKind = want;
            arrayMapped = want != WindowKind.Error;
            windowInitialised = true;
            foreach(var cpu in sysbus.GetCPUs().OfType<TranslationCPU>()) cpu.ClearTranslationCache();
        }

        internal uint FirstAccessRead(long offset, int width)
        {
            NoteFirstAccess();
            if(width == 4) return device.Array.ReadDoubleWord(offset);
            if(width == 2) return device.Array.ReadWord(offset);
            return device.Array.ReadByte(offset);
        }

        internal void FirstAccessWrite(long offset, uint value, int width)
        {
            NoteFirstAccess();
            if(device.MappedWritesAreData)
            {
                if(width == 4) device.Array.WriteDoubleWord(offset, value);
                else if(width == 2) device.Array.WriteWord(offset, (ushort)value);
                else device.Array.WriteByte(offset, (byte)value);
                return;
            }
            ErrorWindowWrite(offset, value, width);
        }

        private void NoteFirstAccess()
        {
            if(mappedAccessSeen) return;
            mappedAccessSeen = true;
            busy = true;
            // Swap to the array at once: the CPU may fetch code from the window
            // right after this access (e.g. the bootloader's jump).
            UpdateWindow();
        }

        private enum WindowKind { Error, FirstAccess, Array }
        private WindowKind windowKind;
        private bool mappedAccessSeen, aliasRegistered;
        private SedsOctospiFirstAccessWindow firstAccessWindow;

        private ulong WindowBytes { get { return device == null ? 0x10000000UL : device.SizeBytes; } }

        internal uint ErrorWindowRead(long offset, int width)
        {
            var why = (cr & CrEn) == 0 ? "OCTOSPI disabled" : Mode != 3 ? "not in memory-mapped mode (FMODE=" + Mode + ")"
                : !device.ArrayReadable ? device.DeviceName + " array not readable" : "register space";
            axiErrors++;
            if(axiErrors <= 50 || axiErrors % 10000 == 0)
            {
                this.Log(LogLevel.Error, "SEDS_ERROR SEDS_OCTOSPI{0}_AXI_ERROR read 0x{1:X8} ({2}) pc=0x{3:X8} lr=0x{4:X8} count={5}",
                    instance, mappedBase + (ulong)offset, why, Pc(), Lr(), axiErrors);
            }
            uint value = 0;
            if(Mode == 3 && (cr & CrEn) != 0 && device != null)
            {
                for(var i = 0; i < width; i++) value |= (uint)device.ReadUnmapped((ulong)offset + (ulong)i) << (8 * i);
            }
            return value;
        }

        internal void ErrorWindowWrite(long offset, uint value, int width)
        {
            if(Mode == 3 && (cr & CrEn) != 0 && device != null && !device.MappedWritesAreData)
            {
                // A memory-mapped write to flash is a HyperBus write transaction,
                // i.e. a command cycle (RM0468 25.4.14 recommends against it).
                var bytes = new byte[width];
                for(var i = 0; i < width; i++) bytes[i] = (byte)(value >> (8 * i));
                this.Log(LogLevel.Warning, "OCTOSPI{0}: memory-mapped write 0x{1:X} to flash at 0x{2:X8} pc=0x{3:X8}",
                    instance, value, mappedBase + (ulong)offset, Pc());
                device.Write(false, (ulong)offset >> 1, bytes, Timing(true));
                return;
            }
            axiErrors++;
            this.Log(LogLevel.Error, "SEDS_ERROR SEDS_OCTOSPI{0}_AXI_ERROR write 0x{1:X8} pc=0x{2:X8}", instance, mappedBase + (ulong)offset, Pc());
        }

        // ------------------------------------------------------------- clocks

        // OCTOSPI kernel clock (RM0468 8.7.18 D1CCIPR.OCTOSPISEL) divided by
        // DCR2.PRESCALER+1 (25.7.3). Computed from the RCC registers each time.
        public double BusClockHz()
        {
            var kernel = KernelClockHz();
            return kernel / (((dcr2 & 0xFF) + 1));
        }

        public double KernelClockHz()
        {
            if(rcc == null) return 0;
            var sel = (rcc.ReadDoubleWord(0x4C) >> 4) & 3;
            switch(sel)
            {
            case 0: return Hclk3Hz();
            case 1: return PllOutputHz(1, 1);
            case 2: return PllOutputHz(2, 2);
            default: return 64000000; // per_ck default HSI
            }
        }

        public double SysclkHz()
        {
            var sws = (rcc.ReadDoubleWord(0x10) >> 3) & 7;     // 8.7.6 CFGR.SWS
            switch(sws)
            {
            case 0: return 64000000.0 / (1 << (int)((rcc.ReadDoubleWord(0) >> 3) & 3)); // HSI/HSIDIV
            case 1: return 4000000;
            case 2: return hseHz;
            case 3: return PllOutputHz(1, 0);
            default: return 0;
            }
        }

        public double Hclk3Hz()
        {
            var d1 = rcc.ReadDoubleWord(0x18);                  // 8.7.7 D1CFGR
            var cpu = SysclkHz() / AhbDiv((d1 >> 8) & 0xF);     // D1CPRE
            return cpu / AhbDiv(d1 & 0xF);                      // HPRE
        }

        private static double AhbDiv(uint code)
        {
            if(code < 8) return 1;
            var table = new[] { 2, 4, 8, 16, 64, 128, 256, 512 };
            return table[code - 8];
        }

        // output: 0=P, 1=Q, 2=R (8.7.12 PLLxDIVR, 8.7.10 PLLCKSELR, 8.7.13 FRACR)
        public double PllOutputHz(int pll, int output)
        {
            var ck = rcc.ReadDoubleWord(0x28);
            var src = ck & 3;
            double input = src == 0 ? 64000000 : src == 1 ? 4000000 : src == 2 ? hseHz : 0;
            var m = (ck >> (4 + 8 * (pll - 1))) & 0x3F;
            if(m == 0) return 0;
            var divr = rcc.ReadDoubleWord(0x30 + 8 * (pll - 1));
            var frac = rcc.ReadDoubleWord(0x34 + 8 * (pll - 1));
            var cfgr = rcc.ReadDoubleWord(0x2C);
            var fracEnabled = (cfgr & (1u << (4 * (pll - 1)))) != 0;
            var n = (divr & 0x1FF) + 1 + (fracEnabled ? ((frac >> 3) & 0x1FFF) / 8192.0 : 0);
            var div = ((divr >> (9 + 7 * output)) & 0x7F) + 1;
            return input / m * n / div;
        }

        private void CheckClock()
        {
            if(device == null || rcc == null) return;
            var hz = BusClockHz();
            if(Math.Abs(hz - lastCheckedClock) < 1) return;
            lastCheckedClock = hz;
            this.Log(LogLevel.Info, "OCTOSPI{0}: kernel {1:F1} MHz, HyperBus CK {2:F1} MHz", instance, KernelClockHz() / 1e6, hz / 1e6);
            // OCTOSPI maximum frequency in DTR with DQS is a datasheet value
            // (STM32H735 DS13315); it is not checked here.
        }

        // -------------------------------------------------------------- misc

        internal void SetManager(SedsStm32Octospim manager) { this.manager = manager; }

        private uint Pc()
        {
            var cpu = machine.GetSystemBus(this).GetCPUs().OfType<ICPU>().FirstOrDefault();
            return cpu == null ? 0u : (uint)cpu.PC.RawValue;
        }
        private uint Lr()
        {
            var cpu = machine.GetSystemBus(this).GetCPUs().OfType<ICPUWithRegisters>().FirstOrDefault();
            return cpu == null ? 0u : (uint)cpu.GetRegister(14).RawValue;
        }

        // Host-side preload of the attached device's array (factory fixture).
        public void LoadImage(string path, long offset)
        {
            var bytes = System.IO.File.ReadAllBytes(path);
            device.Array.WriteBytes(offset, bytes);
            this.Log(LogLevel.Info, "OCTOSPI{0}: host loaded {1} bytes into {2} at 0x{3:X}", instance, bytes.Length, device.DeviceName, offset);
        }
        public ISedsHyperBusDevice GetDevice() { return device; }

        public ulong GetIndirectReads() { return indirectReads; }
        public ulong GetIndirectWrites() { return indirectWrites; }
        public ulong GetAxiErrors() { return axiErrors; }
        public ulong GetIgnoredWrites() { return ignoredWrites; }
        public bool IsArrayMapped() { return arrayMapped; }

        private const uint CrEn = 1, CrAbort = 2, CrDmaEn = 4;

        private readonly IMachine machine;
        private readonly ulong mappedBase;
        private readonly IDoubleWordPeripheral rcc;
        private readonly int instance;
        private readonly uint hseHz;
        private ISedsHyperBusDevice device;
        private SedsStm32Octospim manager;
        private SedsOctospiErrorWindow errorWindow;
        private bool arrayMapped, windowInitialised, warnedDevsize;
        private readonly HashSet<string> warnedFrame = new HashSet<string>();
        private double lastCheckedClock = -1;
        private uint cr, dcr1, dcr2, dcr3, dcr4, dlr, ar, psmkr, psmar, pir, ccr, tcr, ir, abr, lptr;
        private uint wpccr, wptcr, wpir, wpabr, wccr, wtcr, wir, wabr, hlcr;
        private bool tcf, tef, smf, tof, busy;
        private readonly Queue<byte> fifo = new Queue<byte>();
        private List<byte> pendingWrite;
        private long readRemaining;
        private ulong indirectReads, indirectWrites, axiErrors, ignoredWrites, aborts;
    }

    // Covers the memory-mapped region whenever the array cannot be accessed.
    public sealed class SedsOctospiErrorWindow : IDoubleWordPeripheral, IWordPeripheral, IBytePeripheral, IKnownSize
    {
        public SedsOctospiErrorWindow(SedsStm32Octospi owner, long size) { this.owner = owner; this.size = size; }
        public long Size { get { return size; } }
        public void Reset() { }
        public uint ReadDoubleWord(long offset) { return owner.ErrorWindowRead(offset, 4); }
        public ushort ReadWord(long offset) { return (ushort)owner.ErrorWindowRead(offset, 2); }
        public byte ReadByte(long offset) { return (byte)owner.ErrorWindowRead(offset, 1); }
        public void WriteDoubleWord(long offset, uint value) { owner.ErrorWindowWrite(offset, value, 4); }
        public void WriteWord(long offset, ushort value) { owner.ErrorWindowWrite(offset, value, 2); }
        public void WriteByte(long offset, byte value) { owner.ErrorWindowWrite(offset, value, 1); }
        private readonly SedsStm32Octospi owner;
        private readonly long size;
    }

    public sealed class SedsOctospiFirstAccessWindow : IDoubleWordPeripheral, IWordPeripheral, IBytePeripheral, IKnownSize
    {
        public SedsOctospiFirstAccessWindow(SedsStm32Octospi owner, long size) { this.owner = owner; this.size = size; }
        public long Size { get { return size; } }
        public void Reset() { }
        public uint ReadDoubleWord(long offset) { return owner.FirstAccessRead(offset, 4); }
        public ushort ReadWord(long offset) { return (ushort)owner.FirstAccessRead(offset, 2); }
        public byte ReadByte(long offset) { return (byte)owner.FirstAccessRead(offset, 1); }
        public void WriteDoubleWord(long offset, uint value) { owner.FirstAccessWrite(offset, value, 4); }
        public void WriteWord(long offset, ushort value) { owner.FirstAccessWrite(offset, value, 2); }
        public void WriteByte(long offset, byte value) { owner.FirstAccessWrite(offset, value, 1); }
        private readonly SedsStm32Octospi owner;
        private readonly long size;
    }

    // OCTOSPI I/O manager, RM0468 chapter 26. Registers 26.5: CR (0x00) and
    // PCR1..PCR2 (0x04, 0x08). Only the direct (non-multiplexed) mapping used
    // by one controller per port is modelled.
    public sealed class SedsStm32Octospim : IDoubleWordPeripheral, IKnownSize
    {
        public SedsStm32Octospim(SedsStm32Octospi ospi1 = null, SedsStm32Octospi ospi2 = null)
        {
            this.ospi1 = ospi1;
            this.ospi2 = ospi2;
            if(ospi1 != null) ospi1.SetManager(this);
            if(ospi2 != null) ospi2.SetManager(this);
            Reset();
        }
        public long Size { get { return 0x400; } }
        public void Reset()
        {
            cr = 0;
            // 26.5.2 OCTOSPIM_PCRn reset values: PCR1 0x03010111 (port 1 from
            // OCTOSPI1), PCR2 0x07050333 (port 2 from OCTOSPI2).
            pcr[0] = 0x03010111u;
            pcr[1] = 0x07050333u;
        }
        public uint ReadDoubleWord(long offset)
        {
            if(offset == 0) return cr;
            if(offset == 4 || offset == 8) return pcr[(offset - 4) / 4];
            return 0;
        }
        public void WriteDoubleWord(long offset, uint value)
        {
            if(offset == 0)
            {
                cr = value & 0x00FF0001u; // 26.5.1: REQ2ACK_TIME[23:16], MUXEN[0]
                if((cr & 1) != 0) Log("SEDS_NOT_MODELLED OCTOSPIM multiplexed mode (MUXEN, 26.3.2)");
            }
            else if(offset == 4 || offset == 8) pcr[(offset - 4) / 4] = value & 0x07070333u;
        }

        // A controller is routed when a port has CLKEN and CLKSRC selecting it,
        // NCSEN with NCSSRC selecting it (26.5.2 OCTOSPIM_PCRn).
        public bool PortConfiguredFor(int instance)
        {
            var want = instance == 1 ? 0u : 1u;
            for(var i = 0; i < 2; i++)
            {
                var p = pcr[i];
                var clk = (p & 1) != 0 && ((p >> 1) & 1) == want;
                var ncs = (p & (1u << 8)) != 0 && ((p >> 9) & 1) == want;
                if(clk && ncs) return true;
            }
            return false;
        }

        private void Log(string text)
        {
            this.Log(LogLevel.Error, text);
        }
        private readonly SedsStm32Octospi ospi1, ospi2;
        private uint cr;
        private readonly uint[] pcr = new uint[2];
    }
}
