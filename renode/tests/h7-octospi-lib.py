# Contract checks for the STM32H72x/73x OCTOSPI + HyperBus memory models.
# Run by h7-octospi.resc inside the Renode monitor (python command).
b = monitor.Machine['sysbus']
o1 = monitor.Machine['sysbus.octospi1']
o2 = monitor.Machine['sysbus.octospi2']
fl = o1.GetDevice()
ram = o2.GetDevice()
v = monitor.Machine['sysbus.vrefbuf']
O1, O2 = 0x52005000, 0x5200A000

def setup(base, tacc, fixed, wzl, mtyp=4):
    b.WriteDoubleWord(base + 0x000, 0)                      # EN=0, FMODE=0
    b.WriteDoubleWord(base + 0x008, (mtyp << 24) | (25 << 16))  # MTYP, DEVSIZE=25 (64 MiB)
    b.WriteDoubleWord(base + 0x00C, 4)                      # PRESCALER
    b.WriteDoubleWord(base + 0x200, (tacc << 8) | (2 if wzl else 0) | (1 if fixed else 0))
    hb = (1 << 29) | (1 << 27) | (4 << 24) | (3 << 12) | (1 << 11) | (4 << 8)  # CCR (RM0468 25.7.22): DQSE, DDTR, DMODE=8 lines, ADSIZE=32, ADDTR, ADMODE=8 lines
    b.WriteDoubleWord(base + 0x100, hb)
    b.WriteDoubleWord(base + 0x180, hb)

def indirect_write16(base, word, value):
    b.WriteDoubleWord(base + 0x000, 1)                      # FMODE=0 indirect write, EN
    b.WriteDoubleWord(base + 0x040, 1)                      # DLR = 2 bytes
    b.WriteDoubleWord(base + 0x048, word * 2)
    b.WriteWord(base + 0x050, value)

def indirect_read16(base, word):
    b.WriteDoubleWord(base + 0x000, (1 << 28) | 1)          # FMODE=1 indirect read
    b.WriteDoubleWord(base + 0x040, 1)
    b.WriteDoubleWord(base + 0x048, word * 2)               # AR write starts the read (25.4.8)
    return b.ReadWord(base + 0x050)

