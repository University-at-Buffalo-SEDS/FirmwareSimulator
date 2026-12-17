exec(open('/opt/firmware-sim/renode/tests/h7-octospi-lib.py').read())
# 1 s later the 773 ms typical erase is over.
assert not fl.Busy and fl.GetErases() == 1
indirect_write16(O1, 0x555, 0x70)
assert indirect_read16(O1, 0) & 0x80
assert indirect_read16(O1, 0x1000) == 0xFFFF
print('HYPERFLASH_SECTOR_ERASE_TIME_PASS')

# Memory-mapped mode maps the array at 0x90000000 (RM0468 25.4.10).
fl.Array.WriteDoubleWord(0x40400, 0xCAFEF00D)
b.WriteDoubleWord(O1 + 0x000, (3 << 28) | 1)
assert o1.IsArrayMapped()
assert b.ReadDoubleWord(0x90040400) == 0xCAFEF00D
# Register writes while BUSY (set by the mapped access) are ignored (25.4.14).
ignored = o1.GetIgnoredWrites()
b.WriteDoubleWord(O1 + 0x200, 0)
assert o1.GetIgnoredWrites() == ignored + 1
b.WriteDoubleWord(O1 + 0x000, (3 << 28) | 1 | 2)            # ABORT (25.4.17)
assert b.ReadDoubleWord(O1 + 0x020) & 0x20 == 0             # BUSY cleared
print('OCTOSPI_MEMORY_MAPPED_PASS')
# FMODE stays 3 after the abort, but BUSY only rises again on the next mapped
# access (25.4.10), so register writes are accepted until then.
b.WriteDoubleWord(O1 + 0x000, (3 << 28) | 1 | 2)
assert b.ReadDoubleWord(O1 + 0x020) & 0x20 == 0
b.WriteDoubleWord(O1 + 0x200, 0x1002)
assert o1.GetIgnoredWrites() == ignored + 1 and b.ReadDoubleWord(O1 + 0x200) == 0x1002
b.ReadDoubleWord(0x90040400)
assert b.ReadDoubleWord(O1 + 0x020) & 0x20
b.WriteDoubleWord(O1 + 0x000, (3 << 28) | 1 | 2)
print('OCTOSPI_BUSY_ON_FIRST_MAPPED_ACCESS_PASS')

# A latency that does not match MEMLAT 16 (here fixed 2x6=12) gives bad data.
setup(O1, 6, True, True)
b.WriteDoubleWord(O1 + 0x000, (1 << 28) | 1)
b.WriteDoubleWord(O1 + 0x040, 3)
b.WriteDoubleWord(O1 + 0x048, 0x40400)
assert b.ReadDoubleWord(O1 + 0x050) != 0xCAFEF00D
print('HYPERFLASH_LATENCY_MISMATCH_PASS')

# HyperRAM: CR0 write needs register space (MTYP=5) and WZL; data round trip.
setup(O2, 6, True, True, mtyp=5)
indirect_write16(O2, 0x800, 0x8F1F)
setup(O2, 6, True, False)
b.WriteDoubleWord(O2 + 0x000, (3 << 28) | 1)
assert o2.IsArrayMapped()
b.WriteDoubleWord(0x70001000, 0x11223344)
assert b.ReadDoubleWord(0x70001000) == 0x11223344
print('HYPERRAM_MAPPED_PASS')

# CR0 bit 15 = 0 is deep power-down: the array is gone from the bus.
b.WriteDoubleWord(O2 + 0x000, (3 << 28) | 1 | 2)
setup(O2, 6, True, True, mtyp=5)
indirect_write16(O2, 0x800, 0x0F1F)
setup(O2, 6, True, False)
b.WriteDoubleWord(O2 + 0x000, (3 << 28) | 1)
assert not o2.IsArrayMapped()
print('HYPERRAM_DEEP_POWER_DOWN_PASS')

# RCC_RSR (RM0468 8.7.38): power-on value; RMVF clears.
r = monitor.Machine['sysbus.rcc']
rsr = b.ReadDoubleWord(0x580244D0); print("RSR", hex(rsr))
assert rsr == 0x00FA0000, hex(rsr)
b.WriteDoubleWord(0x580244D0, 1 << 16)
assert b.ReadDoubleWord(0x580244D0) == 1 << 16   # flags cleared; RMVF is set and cleared by software (8.7.38)
print('RCC_RSR_POWER_ON_RMVF_PASS')
