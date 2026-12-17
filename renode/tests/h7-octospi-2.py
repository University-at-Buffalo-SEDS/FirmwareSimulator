exec(open('/opt/firmware-sim/renode/tests/h7-octospi-lib.py').read())
# Program finished (570 us typical): data reads back.
assert indirect_read16(O1, 0x1000) == 0x1234
print('HYPERFLASH_WORD_PROGRAM_PASS')

# Sector erase of sector 0: busy, no array read while it runs.
for w, val in ((0x555, 0xAA), (0x2AA, 0x55), (0x555, 0x80), (0x555, 0xAA), (0x2AA, 0x55)):
    indirect_write16(O1, w, val)
indirect_write16(O1, 0, 0x30)
assert fl.Busy
before = fl.GetArrayReadsDuringEmbeddedOperation()
assert indirect_read16(O1, 0x1000) != 0x1234
assert fl.GetArrayReadsDuringEmbeddedOperation() == before + 1
indirect_write16(O1, 0x555, 0x70)
assert not (indirect_read16(O1, 0) & 0x80)
print('HYPERFLASH_NO_READ_WHILE_ERASE_PASS')
