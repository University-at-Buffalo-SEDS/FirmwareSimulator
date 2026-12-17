using System;
using System.Collections.Generic;
using Antmicro.Renode.Core;
using Antmicro.Renode.Logging;
using Antmicro.Renode.Peripherals.Bus;
using Antmicro.Renode.Peripherals.Memory;
using Antmicro.Renode.Time;

// HyperBus memories for SedsStm32Octospi.
//
// SedsHyperFlashS26HL: Infineon S26HL512T (SEMPER, HyperBus, 3.0 V),
// datasheet 002-12337 Rev. AD. Sections and tables cited inline as "DS".
// SedsHyperRam: HyperRAM with the HyperBus register convention (ID0/ID1 at
// register words 0/1, CR0/CR1 at 0x800/0x801). The ISSI IS66WVH64M8 datasheet
// was not available while writing this model; values marked "generic" come
// from the HyperRAM register convention and must be checked against it.
//
// Bus byte order: byte 0 of each 16-bit HyperBus word in the OCTOSPI FIFO /
// AXI order is DQ[7:0] (the word is little-endian in memory). RM0468 does not
// state the order; ST's own S70KL1281 HyperRAM driver passes a little-endian
// uint16_t to HAL_OSPI_Transmit for CR0, which only works with this order.
namespace Antmicro.Renode.Peripherals.Miscellaneous
{
    public sealed class SedsHyperFlashS26HL : ISedsHyperBusDevice, IPeripheral
    {
        public SedsHyperFlashS26HL(IMachine machine, MappedMemory array, SedsStm32Octospi controller = null,
            bool hyperBusDefaultBoot = true, bool worstCaseTimes = false, double eraseTimeScale = 1.0)
        {
            this.machine = machine;
            this.array = array;
            this.hyperBusDefaultBoot = hyperBusDefaultBoot;
            this.worstCaseTimes = worstCaseTimes;
            // Simulation-speed knob, not device behaviour: erase busy time is
            // multiplied by this factor. Firmware busy-polls status at full CPU
            // speed, which is costly to emulate; runs that use < 1.0 must say so.
            this.eraseTimeScale = eraseTimeScale;
            if(eraseTimeScale != 1.0)
                this.Log(LogLevel.Warning, "SEDS_NOT_MODELLED HyperFlash: erase times scaled by {0} (simulation speed)", eraseTimeScale);
            // Erased state at construction; Renode keeps MappedMemory content across
            // machine resets, as the real flash keeps it across MCU resets.
            array.ResetByte = 0xFF;
            array.ZeroAll();
            PowerOn();
            if(controller != null) controller.AttachDevice(this);
        }

        public string DeviceName { get { return "HyperFlash S26HL512T"; } }
        public ulong SizeBytes { get { return (ulong)array.Size; } }
        public MappedMemory Array { get { return array; } }
        public bool MappedWritesAreData { get { return false; } }
        public event Action ReadabilityChanged;

        public bool ArrayReadable
        {
            get { return hyperBusMode && mappedTimingOk && state == State.Read && !Busy && !suspendedErase && idSector < 0 && !statusPending; }
        }

        // The MCU reset does not reach the flash (FLASH_RESET# is a GPIO, PF14).
        // Renode calls Reset() on machine reset; keep the device state.
        public void Reset() { }

        // DS 3.1/5: POR or hardware reset (RESET#) returns to read mode, clears
        // status, ends embedded operations (data in an interrupted erase/program
        // is undefined, modelled as left as is) and reloads volatile registers.
        public void DeviceReset()
        {
            if(Busy) this.Log(LogLevel.Warning, "HyperFlash: reset during an embedded operation; affected data undefined");
            PowerOn();
            Changed();
        }

        private void PowerOn()
        {
            hyperBusMode = hyperBusDefaultBoot;  // DS ordering info: model 00 = x8 boot, 01 = x1 (SPI) boot
            state = State.Read;
            unlock = 0;
            idSector = -1;
            statusPending = false;
            status = 0xFE80; // DS Table 70: STRV[15:9] read 1, RDYBSY=1
            busyUntil = TimeInterval.Empty;
            busyKind = Busy0.None;
            suspendedErase = false;
            memlat = 16;     // DS Table 67: CFR1 MEMLAT default 1011b = 16 clocks
            doubleLatency = false; // DS Table 69: CFR2 PGLTNS default 1 = single
            mappedTimingOk = true;
        }

        // ------------------------------------------------------------ writes

        public void Write(bool registerSpace, ulong wordAddress, byte[] data, SedsHyperBusTiming timing)
        {
            // DS 3.2: SEMPER does not distinguish memory and register space.
            if(!hyperBusMode)
            {
                LogOnce("x1", LogLevel.Error, "SEDS_ERROR HyperFlash is in legacy (x1) SPI mode after POR (OPN model 01): HyperBus write ignored. DS ch.11, CFR3[1] INTFTP");
                return;
            }
            if(!timing.WriteZeroLatency)
            {
                // DS 2.4: write transactions carry no latency; with WZL=0 the
                // controller inserts tACC and the device takes those cycles as data.
                LogOnce("wzl", LogLevel.Error, "SEDS_ERROR SEDS_HYPERBUS_LATENCY_MISMATCH HyperFlash write with HLCR.WZL=0: data phase misaligned, command ignored");
                return;
            }
            CheckClock(timing);
            for(var i = 0; i + 1 < data.Length; i += 2)
            {
                Command(wordAddress + (ulong)(i / 2), (ushort)(data[i] | (data[i + 1] << 8)));
            }
            if((data.Length & 1) != 0) this.Log(LogLevel.Warning, "HyperFlash: odd write length {0}", data.Length);
        }

        private void Command(ulong word, ushort value)
        {
            UpdateBusy();
            var low12 = word & 0xFFF;
            var sector = (long)(word >> SectorWordShift);
            var cmd = value & 0xFF;
            commandsSeen++;

            if(state == State.BufferCount || state == State.BufferData || state == State.BufferConfirm)
            {
                BufferCycle(word, value);
                return;
            }
            if(state == State.WordProgram)
            {
                state = State.Read;
                StartProgram(word, new[] { value }, 1);
                return;
            }
            if(Busy)
            {
                // DS 3.2: during an EA only status read and suspend are accepted.
                if(low12 == 0x555 && cmd == 0x70) { statusPending = true; Changed(); return; }
                if(cmd == 0xB0 && busyKind == Busy0.Erase) { SuspendErase(); return; }
                if(cmd == 0x51)
                {
                    LogOnce("psusp", LogLevel.Error, "SEDS_NOT_MODELLED HyperFlash program suspend (DS 4.12.1.1)");
                    return;
                }
                ignoredDuringEa++;
                this.Log(LogLevel.Warning, "HyperFlash: command 0x{0:X4} at word 0x{1:X} ignored during embedded operation", value, word);
                return;
            }
            switch(unlock)
            {
            case 0:
                if(low12 == 0x555 && cmd == 0xAA) { unlock = 1; return; }
                if(low12 == 0x555 && cmd == 0x70) { statusPending = true; Changed(); return; }      // RDVSTR_2_0
                if(low12 == 0x555 && cmd == 0x71) { status &= 0xFFC4; status |= 0x80; return; }       // CLVSTR_1_0: clear ERSERR, PRGERR, WRBFAB, SPROTE
                if(cmd == 0xF0) { ExitAso(); return; }                                                // SRASOE/ASOEXT
                if(cmd == 0x30 && suspendedErase) { ResumeErase(); return; }                          // RSERSE_1_0
                if((low12 & 0xFF) == 0x55 && cmd == 0x98) { EnterId(sector); return; }                // IDSFE2_1_1
                if(cmd == 0x50 || cmd == 0x33 || cmd == 0xD0 || cmd == 0xC3 || cmd == 0x3C)
                {
                    LogOnce("c" + cmd, LogLevel.Error, string.Format("SEDS_NOT_MODELLED HyperFlash command 0x{0:X2}", cmd));
                    return;
                }
                this.Log(LogLevel.Warning, "HyperFlash: unrecognised write 0x{0:X4} at word 0x{1:X} (read mode)", value, word);
                return;
            case 1:
                unlock = (low12 == 0x2AA && cmd == 0x55) ? 2 : 0;
                return;
            case 2:
                unlock = 0;
                if(eraseSetup)
                {
                    eraseSetup = false;
                    if(cmd == 0x30) { StartErase(sector); return; }                                   // ERSCTR_6_0
                    if(low12 == 0x555 && cmd == 0x10) { StartChipErase(); return; }                   // ERCHIP_6_0
                    this.Log(LogLevel.Warning, "HyperFlash: erase sequence ended with 0x{0:X4}", value);
                    return;
                }
                if(low12 == 0x555 && cmd == 0x90) { EnterId(sector); return; }                       // IDSFE1_3_1
                if(low12 == 0x555 && cmd == 0xA0) { state = State.WordProgram; return; }              // PGWORD_4_0
                if(cmd == 0x25) { state = State.BufferCount; bufferSector = sector; return; }         // LDBUFR_6_0
                if(low12 == 0x555 && cmd == 0x80) { eraseSetup = true; return; }
                if(cmd == 0xF0) { status &= 0xFFE7; ExitAso(); return; }                              // RSTWBA_3_0
                if(low12 == 0x555 && cmd == 0xF5)
                {
                    this.Log(LogLevel.Error, "SEDS_ERROR HyperFlash: Enter SPI mode (ENSPIM_3_0): device leaves HyperBus");
                    hyperBusMode = false; Changed(); return;
                }
                LogOnce("u" + cmd, LogLevel.Error, string.Format("SEDS_NOT_MODELLED HyperFlash unlocked command 0x{0:X2} (registers, protection, SSR, ECC, CRC, DPD; DS Table 121)", cmd));
                return;
            }
        }

        // DS 4.10.1.2 write buffer programming and its abort rules.
        private void BufferCycle(ulong word, ushort value)
        {
            var sector = (long)(word >> SectorWordShift);
            switch(state)
            {
            case State.BufferCount:
                if(sector != bufferSector || value > 255) { BufferAbort("word count sector/size"); return; }
                bufferCount = value + 1;
                bufferWords.Clear();
                state = State.BufferData;
                return;
            case State.BufferData:
                if(bufferWords.Count == 0)
                {
                    if(sector != bufferSector) { BufferAbort("start address outside sector"); return; }
                    bufferStart = word;
                    if((word >> 8) != ((word + (ulong)bufferCount - 1) >> 8)) { BufferAbort("buffer crosses a 512-byte line"); return; }
                }
                else if(word != bufferStart + (ulong)bufferWords.Count)
                {
                    BufferAbort("data address not sequential / outside line");
                    return;
                }
                bufferWords.Add(value);
                if(bufferWords.Count == bufferCount) state = State.BufferConfirm;
                return;
            case State.BufferConfirm:
                if((value & 0xFF) != 0x29 || sector != bufferSector) { BufferAbort("no Program Buffer to Flash (29h) at SA"); return; }
                state = State.Read;
                StartProgram(bufferStart, bufferWords.ToArray(), bufferWords.Count);
                return;
            }
        }

        private void BufferAbort(string why)
        {
            state = State.Read;
            status |= (1 << 3) | (1 << 4); // WRBFAB + PRGERR (DS Table 70)
            bufferAborts++;
            this.Log(LogLevel.Error, "SEDS_HYPERFLASH_WRITE_BUFFER_ABORT {0}", why);
        }

        private void StartProgram(ulong word, ushort[] words, int count)
        {
            var sector = (long)(word >> SectorWordShift);
            if(suspendedErase && sector == suspendedSector)
            {
                status |= 1 << 4;
                this.Log(LogLevel.Error, "SEDS_ERROR HyperFlash: program into the erase-suspended sector");
                return;
            }
            for(var i = 0; i < count; i++)
            {
                var offset = (long)((word + (ulong)i) * 2);
                var old = array.ReadWord(offset);
                array.WriteWord(offset, (ushort)(old & words[i]));  // NOR: program only clears bits
            }
            programs++;
            programmedBytes += (ulong)count * 2;
            status &= 0xFFE7;              // the next successful program clears WRBFAB/PRGERR
            // DS Table 131 tPP: 256 KB sectors, 256 B 430 us / 512 B 570 us typical,
            // 1700 us max. Interpolated by size.
            var us = worstCaseTimes ? 1700.0 : 290.0 + 280.0 * count / 256.0;
            StartBusy(Busy0.Program, TimeInterval.FromMicroseconds((ulong)us));
        }

        private void StartErase(long sector)
        {
            if(suspendedErase)
            {
                this.Log(LogLevel.Warning, "HyperFlash: erase ignored while another erase is suspended (DS 4.12.1.2)");
                return;
            }
            eraseSector = sector;
            erases++;
            // DS Table 131 tSE 256 KB: 773 ms typical, 2677 ms max.
            StartBusy(Busy0.Erase, TimeInterval.FromMicroseconds((ulong)((worstCaseTimes ? 2677000.0 : 773000.0) * eraseTimeScale)));
        }

        private void StartChipErase()
        {
            eraseSector = -2;
            erases++;
            StartBusy(Busy0.Erase, TimeInterval.FromMicroseconds((ulong)((worstCaseTimes ? 696e6 : 201e6) * eraseTimeScale)));
        }

        private void StartBusy(Busy0 kind, TimeInterval duration)
        {
            busyKind = kind;
            var now = Now();
            busyUntil = now + duration;
            status &= 0xFF7F;              // RDYBSY = 0
            var token = ++busyToken;
            machine.ScheduleAction(duration, _ => { if(token == busyToken) Complete(); });
            Changed();
        }

        private void UpdateBusy()
        {
            if(busyKind != Busy0.None && Now() >= busyUntil) Complete();
        }

        private void Complete()
        {
            if(busyKind == Busy0.None) return;
            if(busyKind == Busy0.Erase)
            {
                if(eraseSector == -2) { array.ZeroAll(); }
                else
                {
                    var start = eraseSector * SectorBytes;
                    for(long i = 0; i < SectorBytes; i += 4) array.WriteDoubleWord(start + i, 0xFFFFFFFFu);
                }
            }
            busyKind = Busy0.None;
            status |= 0x80;
            Changed();
        }

        private void SuspendErase()
        {
            // DS 4.12.1.2; tPEDS <= 100 us (Table 131). The suspend completes after
            // the maximum time; RDYBSY then reads 1 with ERASES set.
            var remaining = busyUntil - Now();
            busyToken++;
            busyKind = Busy0.None;
            suspendedErase = true;
            suspendedSector = eraseSector;
            suspendedRemaining = remaining;
            status = (ushort)((status & 0xFF3F) | 0x40);
            var token = busyToken;
            busyKind = Busy0.Suspending;
            busyUntil = Now() + TimeInterval.FromMicroseconds(100);
            machine.ScheduleAction(TimeInterval.FromMicroseconds(100), _ => { if(token == busyToken) { busyKind = Busy0.None; status |= 0x80; Changed(); } });
            suspends++;
            Changed();
        }

        private void ResumeErase()
        {
            suspendedErase = false;
            status &= 0xFFBF;
            eraseSector = suspendedSector;
            StartBusy(Busy0.Erase, suspendedRemaining);
        }

        private void EnterId(long sector)
        {
            idSector = sector;   // DS 3.2: the ID-SFDP ASO overlays the addressed sector
            Changed();
        }

        private void ExitAso()
        {
            idSector = -1;
            state = State.Read;
            unlock = 0;
            eraseSetup = false;
            Changed();
        }

        // ------------------------------------------------------------- reads

        public byte[] Read(bool registerSpace, ulong wordAddress, int length, SedsHyperBusTiming timing)
        {
            var result = new byte[length];
            if(!hyperBusMode)
            {
                LogOnce("x1r", LogLevel.Error, "SEDS_ERROR HyperFlash is in legacy (x1) SPI mode after POR (OPN model 01): HyperBus read returns undriven bus (0xFF). DS ch.11, CFR3[1] INTFTP");
                for(var i = 0; i < length; i++) result[i] = 0xFF;
                return result;
            }
            UpdateBusy();
            CheckClock(timing);
            for(var i = 0; i < length; i += 2)
            {
                var w = ReadWord(wordAddress + (ulong)(i / 2), true);
                result[i] = (byte)w;
                if(i + 1 < length) result[i + 1] = (byte)(w >> 8);
            }
            if(!LatencyMatches(timing))
            {
                LogOnce("lat" + timing.AccessClocks + timing.FixedLatency, LogLevel.Error, string.Format(
                    "SEDS_HYPERBUS_LATENCY_MISMATCH HyperFlash read: controller {0} clocks (TACC={1}, LM={2}) vs device {3} (MEMLAT, DS Table 68): data corrupted",
                    ControllerLatency(timing), timing.AccessClocks, timing.FixedLatency ? 1 : 0, DeviceLatency));
                Corrupt(result);
            }
            return result;
        }

        private ushort ReadWord(ulong word, bool consumeStatus)
        {
            if(statusPending)
            {
                // DS 3.2: the next read returns the status register and exits SR mode.
                if(consumeStatus) { statusPending = false; Changed(); }
                return status;
            }
            var sector = (long)(word >> SectorWordShift);
            if(busyKind == Busy0.Program || busyKind == Busy0.Erase || busyKind == Busy0.Suspending)
            {
                arrayReadsDuringEa++;
                // DS 2.3: array reads during program/erase are ignored; data undefined.
                return 0xFFFF;
            }
            if(idSector >= 0 && sector == idSector)
            {
                var offset = word & SectorWordMask;
                // DS Table 137, x8 HyperBus ID words at SA+0x800..0x804.
                switch(offset)
                {
                case 0x800: return 0x0034;
                case 0x801: return 0x006A;  // HL-T
                case 0x802: return 0x001A;  // 512 Mb
                case 0x803: return 0x000F;
                case 0x804: return 0x0090;
                }
                LogOnce("sfdp", LogLevel.Error, "SEDS_NOT_MODELLED HyperFlash ID/SFDP ASO contents other than DS Table 137 (returns 0xFFFF)");
                return 0xFFFF;
            }
            if(suspendedErase && sector == suspendedSector)
            {
                return 0x5A5A; // DS 4.12.1.2: undetermined data
            }
            return array.ReadWord((long)(word * 2));
        }

        public byte ReadUnmapped(ulong byteOffset)
        {
            if(!hyperBusMode) return 0xFF;
            UpdateBusy();
            var w = ReadWord(byteOffset >> 1, (byteOffset & 1) == 1);
            return (byte)(w >> (int)(8 * (byteOffset & 1)));
        }

        public void CheckMappedTiming(SedsHyperBusTiming timing)
        {
            var ok = LatencyMatches(timing) && timing.WriteZeroLatency;
            if(!LatencyMatches(timing))
            {
                this.Log(LogLevel.Error, "SEDS_ERROR SEDS_HYPERBUS_LATENCY_MISMATCH HyperFlash memory-mapped: controller {0} clocks vs device {1}: XIP would read wrong data",
                    ControllerLatency(timing), DeviceLatency);
            }
            CheckClock(timing);
            if(ok != mappedTimingOk) { mappedTimingOk = ok; Changed(); }
        }

        public void CheckRefresh(uint refreshClocks, double clockHz) { } // flash needs no refresh

        private int DeviceLatency { get { return doubleLatency ? 2 * memlat : memlat; } }
        // HyperFlash never asks for additional latency (RWDS low during CA), so
        // in variable mode the controller waits TACC; LM=1 forces 2 x TACC
        // (RM0468 25.4.5).
        private static int ControllerLatency(SedsHyperBusTiming t) { return (int)(t.FixedLatency ? 2 * t.AccessClocks : t.AccessClocks); }
        private bool LatencyMatches(SedsHyperBusTiming t) { return ControllerLatency(t) == DeviceLatency; }

        private void CheckClock(SedsHyperBusTiming t)
        {
            if(t.ClockHz <= 0) return;
            // DS ordering "FP" = 166 MHz DDR; DS Table 68 maximum for the MEMLAT code.
            var tableMax = MaxClockForLatency(memlat, doubleLatency);
            var max = Math.Min(166e6, tableMax);
            if(t.ClockHz > max * 1.0000001)
            {
                LogOnce("clk" + (int)(t.ClockHz / 1e5), LogLevel.Error, string.Format(
                    "SEDS_ERROR HyperFlash clock {0:F1} MHz exceeds {1:F0} MHz (FP grade 166 MHz, MEMLAT {2} limit {3:F0} MHz, DS Table 68)",
                    t.ClockHz / 1e6, max / 1e6, memlat, tableMax / 1e6));
            }
        }

        private static double MaxClockForLatency(int clocks, bool dbl)
        {
            int[] lat = { 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 20 };
            int[] single = { 57, 71, 85, 100, 107, 114, 128, 142, 157, 171, 185, 200, 200 };
            int[] dual = { 107, 121, 135, 150, 164, 178, 192, 200, 200, 200, 200, 200, 200 };
            var i = System.Array.IndexOf(lat, clocks);
            return i < 0 ? 0 : (dbl ? dual[i] : single[i]) * 1e6;
        }

        private static void Corrupt(byte[] data)
        {
            // A latency mismatch shifts the data phase: return the bytes rotated
            // by one word and inverted so no value matches by accident.
            if(data.Length == 0) return;
            var copy = (byte[])data.Clone();
            for(var i = 0; i < data.Length; i++) data[i] = (byte)~copy[(i + 2) % data.Length];
        }

        private void LogOnce(string key, LogLevel level, string text)
        {
            if(logged.Add(key)) this.Log(level, text);
        }

        private void Changed()
        {
            var readable = ArrayReadable;
            if(readable != lastReadable)
            {
                lastReadable = readable;
                var h = ReadabilityChanged;
                if(h != null) h();
            }
        }

        private TimeInterval Now() { return machine.ElapsedVirtualTime.TimeElapsed; }

        // Host-side preload (factory programming fixture); not a bus operation.
        public void LoadImage(string path, long offset)
        {
            var bytes = System.IO.File.ReadAllBytes(path);
            array.WriteBytes(offset, bytes);
            this.Log(LogLevel.Info, "HyperFlash: host loaded {0} bytes at offset 0x{1:X}", bytes.Length, offset);
        }

        public bool Busy { get { return busyKind != Busy0.None; } }
        public bool IsHyperBusMode() { return hyperBusMode; }
        public ulong GetErases() { return erases; }
        public ulong GetPrograms() { return programs; }
        public ulong GetProgrammedBytes() { return programmedBytes; }
        public ulong GetArrayReadsDuringEmbeddedOperation() { return arrayReadsDuringEa; }
        public ulong GetBufferAborts() { return bufferAborts; }
        public ulong GetSuspends() { return suspends; }
        public ushort GetStatus() { return status; }

        private const int SectorWordShift = 17;            // 256 KB uniform sectors (DS Table 3; TB4KBS default 10b)
        private const ulong SectorWordMask = (1UL << SectorWordShift) - 1;
        private const long SectorBytes = 1L << (SectorWordShift + 1);

        private enum State { Read, WordProgram, BufferCount, BufferData, BufferConfirm }
        private enum Busy0 { None, Program, Erase, Suspending }

        private readonly IMachine machine;
        private readonly MappedMemory array;
        private readonly bool hyperBusDefaultBoot, worstCaseTimes;
        private readonly double eraseTimeScale;
        private readonly HashSet<string> logged = new HashSet<string>();
        private readonly List<ushort> bufferWords = new List<ushort>();
        private bool hyperBusMode, statusPending, eraseSetup, suspendedErase, doubleLatency, mappedTimingOk, lastReadable;
        private State state;
        private Busy0 busyKind;
        private int unlock, memlat, bufferCount;
        private long idSector, bufferSector, eraseSector, suspendedSector;
        private ulong bufferStart, busyToken;
        private ushort status;
        private TimeInterval busyUntil, suspendedRemaining;
        private ulong erases, programs, programmedBytes, arrayReadsDuringEa, bufferAborts, suspends, commandsSeen, ignoredDuringEa;
    }

    public sealed class SedsHyperRam : ISedsHyperBusDevice, IPeripheral
    {
        public SedsHyperRam(IMachine machine, MappedMemory array, SedsStm32Octospi controller = null,
            uint maxClockHz = 166000000, double maxCsLowUs = 4.0)
        {
            this.machine = machine;
            this.array = array;
            this.maxClockHz = maxClockHz;
            this.maxCsLowUs = maxCsLowUs;
            PowerOn();
            if(controller != null) controller.AttachDevice(this);
        }

        public string DeviceName { get { return "HyperRAM"; } }
        public ulong SizeBytes { get { return (ulong)array.Size; } }
        public MappedMemory Array { get { return array; } }
        public bool MappedWritesAreData { get { return true; } }
        public bool ArrayReadable { get { return !deepPowerDown && mappedTimingOk; } }
        public event Action ReadabilityChanged;

        // MCU reset does not reach the HyperRAM (RAM_RESET# is a GPIO, PD13).
        // DRAM content is kept while powered (refresh continues).
        public void Reset() { }
        public void DeviceReset() { PowerOn(); Fire(); }

        private void PowerOn()
        {
            cr0 = 0x8F1F;   // generic HyperRAM CR0 default: normal, 6 clocks, fixed latency, legacy wrap, 32 B
            cr1 = 0xFFC1;
            deepPowerDown = false;
            mappedTimingOk = true;
        }

        public void Write(bool registerSpace, ulong wordAddress, byte[] data, SedsHyperBusTiming timing)
        {
            if(deepPowerDown) { WakeFromDpd(); return; }
            CheckClock(timing);
            if(registerSpace)
            {
                if(!timing.WriteZeroLatency)
                {
                    LogOnce("regwzl", LogLevel.Error, "SEDS_ERROR SEDS_HYPERBUS_LATENCY_MISMATCH HyperRAM register write needs zero latency (WZL=1): ignored");
                    return;
                }
                if(data.Length < 2) return;
                var value = (ushort)(data[0] | (data[1] << 8));
                switch(wordAddress)
                {
                case 0x800:
                    cr0 = value;
                    registerWrites++;
                    this.Log(LogLevel.Info, "HyperRAM CR0 <- 0x{0:X4} (latency {1}, {2} latency)", value, LatencyClocks, Fixed ? "fixed" : "variable");
                    if((value & 0x8000) == 0)
                    {
                        deepPowerDown = true;
                        this.Log(LogLevel.Error, "SEDS_ERROR HyperRAM CR0[15]=0: device enters deep power-down (content lost)");
                    }
                    if(LatencyCode(value) < 0)
                        this.Log(LogLevel.Error, "SEDS_ERROR HyperRAM CR0 latency code 0x{0:X} is reserved", (value >> 4) & 0xF);
                    Fire();
                    return;
                case 0x801: cr1 = value; registerWrites++; return;
                default:
                    this.Log(LogLevel.Warning, "HyperRAM: write to read-only/unknown register word 0x{0:X}", wordAddress);
                    return;
                }
            }
            if(timing.WriteZeroLatency)
            {
                LogOnce("memwzl", LogLevel.Error, "SEDS_ERROR SEDS_HYPERBUS_LATENCY_MISMATCH HyperRAM memory write with WZL=1: data written at wrong address");
                return;
            }
            if(!LatencyMatches(timing))
            {
                LogMismatch(timing);
                return;
            }
            for(var i = 0; i < data.Length; i++) array.WriteByte((long)(wordAddress * 2) + i, data[i]);
        }

        public byte[] Read(bool registerSpace, ulong wordAddress, int length, SedsHyperBusTiming timing)
        {
            var result = new byte[length];
            if(deepPowerDown)
            {
                WakeFromDpd();
                for(var i = 0; i < length; i++) result[i] = 0xFF;
                return result;
            }
            CheckClock(timing);
            if(registerSpace)
            {
                for(var i = 0; i < length; i += 2)
                {
                    var w = RegisterWord(wordAddress + (ulong)(i / 2));
                    result[i] = (byte)w;
                    if(i + 1 < length) result[i + 1] = (byte)(w >> 8);
                }
            }
            else
            {
                for(var i = 0; i < length; i++) result[i] = array.ReadByte((long)(wordAddress * 2) + i);
            }
            if(!LatencyMatches(timing))
            {
                LogMismatch(timing);
                for(var i = 0; i < length; i++) result[i] = (byte)~result[i];
            }
            return result;
        }

        private ushort RegisterWord(ulong word)
        {
            switch(word)
            {
            case 0x800: return cr0;
            case 0x801: return cr1;
            default:
                LogOnce("id", LogLevel.Error, "SEDS_NOT_MODELLED HyperRAM ID0/ID1 register values (ISSI datasheet not available)");
                return 0;
            }
        }

        public byte ReadUnmapped(ulong byteOffset) { return 0xFF; }

        public void CheckMappedTiming(SedsHyperBusTiming timing)
        {
            var ok = LatencyMatches(timing) && !timing.WriteZeroLatency;
            if(!LatencyMatches(timing)) LogMismatch(timing);
            if(timing.WriteZeroLatency)
                this.Log(LogLevel.Error, "SEDS_ERROR SEDS_HYPERBUS_LATENCY_MISMATCH HyperRAM memory-mapped with WZL=1: writes misplaced");
            CheckClock(timing);
            if(ok != mappedTimingOk) { mappedTimingOk = ok; Fire(); }
        }

        public void CheckRefresh(uint refreshClocks, double clockHz)
        {
            if(clockHz <= 0) return;
            if(refreshClocks == 0)
            {
                LogOnce("ref0", LogLevel.Error, string.Format("SEDS_ERROR HyperRAM: OCTOSPI REFRESH=0, CS# low time unbounded (max {0} us generic tCSM)", maxCsLowUs));
                return;
            }
            var us = refreshClocks / clockHz * 1e6;
            if(us > maxCsLowUs)
                LogOnce("ref" + (int)us, LogLevel.Error, string.Format("SEDS_ERROR HyperRAM: REFRESH {0} clocks = {1:F2} us > tCSM {2} us (generic)", refreshClocks, us, maxCsLowUs));
        }

        private void WakeFromDpd()
        {
            // Generic HyperRAM: CS# low exits deep power-down; the transaction
            // that wakes it is lost and the array content is undefined.
            deepPowerDown = false;
            cr0 = 0x8F1F;
            array.ZeroAll(); // content undefined after deep power-down
            this.Log(LogLevel.Error, "SEDS_ERROR HyperRAM woken from deep power-down by a transaction; transaction lost, content undefined");
            Fire();
        }

        // Generic HyperRAM CR0[7:4] initial latency codes.
        private static int LatencyCode(ushort v)
        {
            switch((v >> 4) & 0xF)
            {
            case 0x0: return 5;
            case 0x1: return 6;
            case 0x2: return 7;
            case 0xE: return 3;
            case 0xF: return 4;
            default: return -1;
            }
        }
        private int LatencyClocks { get { return LatencyCode(cr0); } }
        private bool Fixed { get { return (cr0 & 8) != 0; } }

        // Fixed device latency is always 2 x; a controller in variable mode
        // follows RWDS and matches it. Variable device latency is mostly 1 x,
        // so a controller forcing 2 x (LM=1) mismatches.
        private bool LatencyMatches(SedsHyperBusTiming t)
        {
            if(LatencyClocks < 0) return false;
            if(t.AccessClocks != LatencyClocks) return false;
            return Fixed || !t.FixedLatency;
        }

        private void LogMismatch(SedsHyperBusTiming t)
        {
            LogOnce("lat" + t.AccessClocks + t.FixedLatency + cr0, LogLevel.Error, string.Format(
                "SEDS_ERROR SEDS_HYPERBUS_LATENCY_MISMATCH HyperRAM: controller TACC={0} LM={1} vs CR0=0x{2:X4} ({3} clocks, {4})",
                t.AccessClocks, t.FixedLatency ? 1 : 0, cr0, LatencyClocks, Fixed ? "fixed" : "variable"));
        }

        private void CheckClock(SedsHyperBusTiming t)
        {
            if(t.ClockHz > maxClockHz * 1.0000001)
                LogOnce("clk" + (int)(t.ClockHz / 1e5), LogLevel.Error, string.Format("SEDS_ERROR HyperRAM clock {0:F1} MHz exceeds {1:F0} MHz", t.ClockHz / 1e6, maxClockHz / 1e6));
            int[] maxForLatency = { 0, 0, 0, 85, 104, 133, 166, 200 }; // generic HyperRAM latency/frequency
            var lat = LatencyClocks;
            if(lat >= 3 && lat <= 7 && t.ClockHz > maxForLatency[lat] * 1e6 * 1.0000001)
                LogOnce("lclk" + (int)(t.ClockHz / 1e5), LogLevel.Error, string.Format("SEDS_ERROR HyperRAM latency {0} clocks too short for {1:F1} MHz (generic limit {2} MHz)", lat, t.ClockHz / 1e6, maxForLatency[lat]));
        }

        private void LogOnce(string key, LogLevel level, string text) { if(logged.Add(key)) this.Log(level, text); }
        private void Fire() { var h = ReadabilityChanged; if(h != null) h(); }

        public ushort GetCr0() { return cr0; }
        public bool IsDeepPowerDown() { return deepPowerDown; }
        public ulong GetRegisterWrites() { return registerWrites; }

        private readonly IMachine machine;
        private readonly MappedMemory array;
        private readonly uint maxClockHz;
        private readonly double maxCsLowUs;
        private readonly HashSet<string> logged = new HashSet<string>();
        private ushort cr0, cr1;
        private bool deepPowerDown, mappedTimingOk;
        private ulong registerWrites;
    }

    // VREFBUF at 0x58003C00 (RM0468 32.3.1 VREFBUF_CSR 0x00, 32.3.2 VREFBUF_CCR 0x04).
    // On the H7 Prototype an external reference drives VREF+: enabling the
    // buffer would fight it. Every write is reported as an error and the
    // register keeps its reset value (CSR 0x00000002: HIZ=1, ENVR=0).
    public sealed class SedsStm32VrefbufGuard : IDoubleWordPeripheral, IWordPeripheral, IBytePeripheral, IKnownSize
    {
        public ushort ReadWord(long offset) { return (ushort)(ReadDoubleWord(offset & ~3L) >> (int)(8 * (offset & 3))); }
        public byte ReadByte(long offset) { return (byte)(ReadDoubleWord(offset & ~3L) >> (int)(8 * (offset & 3))); }
        public void WriteWord(long offset, ushort value) { WriteDoubleWord(offset, value); }
        public void WriteByte(long offset, byte value) { WriteDoubleWord(offset, value); }
        public SedsStm32VrefbufGuard(IMachine machine) { this.machine = machine; }
        public long Size { get { return 0x400; } }
        public void Reset() { }
        public uint ReadDoubleWord(long offset)
        {
            if(offset == 0x00) return 0x00000002u;
            if(offset == 0x04) return 0x20; // TRIM is factory data (0x000000XX); not modelled
            return 0;
        }
        public void WriteDoubleWord(long offset, uint value)
        {
            writes++;
            uint pc = 0;
            foreach(var cpu in machine.GetSystemBus(this).GetCPUs())
            {
                pc = (uint)cpu.PC.RawValue;
                break;
            }
            this.Log(LogLevel.Error, "SEDS_ERROR SEDS_VREFBUF_WRITE offset=0x{0:X} value=0x{1:X8} pc=0x{2:X8}: VREF+ is driven externally on this board; enabling VREFBUF would damage it",
                offset, value, pc);
        }
        public ulong GetWrites() { return writes; }
        private readonly IMachine machine;
        private ulong writes;
    }
}
