exec(open('/opt/firmware-sim/renode/tests/h7-octospi-lib.py').read())

# VREFBUF: reads give the reset values, any write is an error (board damage).
assert b.ReadDoubleWord(0x58003C00) == 2
b.WriteDoubleWord(0x58003C00, 1)
assert v.GetWrites() == 1
print('VREFBUF_WRITE_FLAGGED_PASS')

# Memory-mapped window is an AXI error until FMODE=3/EN (RM0468 25.4.16).
assert not o1.IsArrayMapped()
b.ReadDoubleWord(0x90000000)
assert o1.GetAxiErrors() == 1
print('OCTOSPI_UNMAPPED_AXI_ERROR_PASS')

# S26HL512T: ID-CFI ASO (datasheet 002-12337 Table: ID word 0x800 = 0x0034).
setup(O1, 16, False, True)
for w, val in ((0x555, 0xAA), (0x2AA, 0x55), (0x555, 0x90)):
    indirect_write16(O1, w, val)
assert indirect_read16(O1, 0x800) == 0x0034
assert indirect_read16(O1, 0x801) == 0x006A
indirect_write16(O1, 0, 0xF0)
print('HYPERFLASH_ID_PASS')

# Status register read: ready (RDYBSY bit 7), unused bits read 1.
indirect_write16(O1, 0x555, 0x70)
assert indirect_read16(O1, 0) & 0x80
print('HYPERFLASH_STATUS_READY_PASS')

# Word program, then sector erase is busy for the datasheet time and the
# array cannot be read meanwhile (no read-while-write).
for w, val in ((0x555, 0xAA), (0x2AA, 0x55), (0x555, 0xA0)):
    indirect_write16(O1, w, val)
indirect_write16(O1, 0x1000, 0x1234)
assert fl.GetPrograms() == 1

# HASH (RM0468 ch. 37): SHA-256("abc") with byte-swapped (8-bit) data.
H = 0x48021400
b.WriteDoubleWord(H + 0x00, (1 << 18) | (1 << 7) | (2 << 4) | (1 << 2))  # ALGO=SHA-256, DATATYPE=8b, INIT
b.WriteDoubleWord(H + 0x08, 24)                                          # NBLW: 24 valid bits
b.WriteDoubleWord(H + 0x04, 0x00636261)                                  # 'a','b','c' in memory order
b.WriteDoubleWord(H + 0x08, 24 | (1 << 8))                               # DCAL
assert b.ReadDoubleWord(H + 0x24) & 2                                    # DCIS
assert b.ReadDoubleWord(H + 0x310) == 0xba7816bf and b.ReadDoubleWord(H + 0x32C) == 0xf20015ad
print('HASH_SHA256_PASS')
