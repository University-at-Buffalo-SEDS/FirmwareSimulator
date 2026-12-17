exec(open('/opt/firmware-sim/renode/tests/h7-octospi-lib.py').read())
# Array content survives memory-mapped window changes (abort, EN=0, re-entry):
# regression for the content loss when the array was unregistered.
fl.Array.WriteDoubleWord(0x40000, 0x4C43494D)
setup(O1, 16, False, True)
for _ in range(3):
    b.WriteDoubleWord(O1 + 0x000, (3 << 28) | 1)
    assert b.ReadDoubleWord(0x90040000) == 0x4C43494D
    b.WriteDoubleWord(O1 + 0x000, (3 << 28) | 1 | 2)
    b.WriteDoubleWord(O1 + 0x000, 0)
assert fl.Array.ReadDoubleWord(0x40000) == 0x4C43494D
print('OCTOSPI_ARRAY_SURVIVES_WINDOW_SWAP_PASS')

# RCC_CR (RM0468 8.7.2): RDY bits follow their ON bits and are not latched
# by a read-modify-write. PLL2ON = bit 26, PLL2RDY = bit 27.
cr = b.ReadDoubleWord(0x58024400)
b.WriteDoubleWord(0x58024400, cr | (1 << 26))
assert b.ReadDoubleWord(0x58024400) & (1 << 27)
b.WriteDoubleWord(0x58024400, b.ReadDoubleWord(0x58024400) & ~(1 << 26))
assert b.ReadDoubleWord(0x58024400) & (1 << 27) == 0
# RCC_BDCR LSERDY (8.7.23), RCC_CSR LSIRDY (8.7.24).
b.WriteDoubleWord(0x58024470, 1); assert b.ReadDoubleWord(0x58024470) & 2
b.WriteDoubleWord(0x58024474, 1); assert b.ReadDoubleWord(0x58024474) & 2
print('RCC_RDY_FOLLOWS_ON_PASS')

# RNG (RM0468 36.7): DRDY only while RNGEN; words differ.
assert b.ReadDoubleWord(0x48021804) & 1 == 0
b.WriteDoubleWord(0x48021800, 4)
assert b.ReadDoubleWord(0x48021804) & 1
w1 = b.ReadDoubleWord(0x48021808); w2 = b.ReadDoubleWord(0x48021808)
assert w1 != w2 and w1 != 0
print('RNG_READY_WHEN_ENABLED_PASS')

# RTC (RM0468 50.6.4 RTC_ISR): INIT -> INITF, RSF set; INIT cleared -> INITF clear.
assert b.ReadDoubleWord(0x5800400C) & 0x40 == 0
b.WriteDoubleWord(0x5800400C, 0x80)
assert b.ReadDoubleWord(0x5800400C) & 0x60 == 0x60
b.WriteDoubleWord(0x5800400C, 0)
assert b.ReadDoubleWord(0x5800400C) & 0x40 == 0
print('RTC_INIT_HANDSHAKE_PASS')
