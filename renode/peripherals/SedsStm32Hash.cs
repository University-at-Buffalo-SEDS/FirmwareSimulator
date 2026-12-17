using System;
using System.Collections.Generic;
using System.Security.Cryptography;
using Antmicro.Renode.Core;
using Antmicro.Renode.Logging;
using Antmicro.Renode.Peripherals.Bus;

namespace Antmicro.Renode.Peripherals.Miscellaneous
{
    // STM32H7 HASH processor, RM0468 ch. 37 (registers 37.7): SHA-1, SHA-224,
    // SHA-256 and MD5 digests over data written to DIN, with the DATATYPE
    // swapping of 37.4.3 and NBLW for the last word. HMAC, DMA, interrupts
    // and context swapping are NOT modelled (logged). The digest is
    // available at once (DCIS set on DCAL); BUSY never reads 1.
    public sealed class SedsStm32Hash : IDoubleWordPeripheral, IKnownSize
    {
        public SedsStm32Hash(IMachine machine) { this.machine = machine; Reset(); }

        public long Size { get { return 0x400; } }

        public void Reset()
        {
            cr = 0; str = 0; imr = 0; dcis = false;
            data.Clear(); digest = new uint[8];
        }

        public uint ReadDoubleWord(long offset)
        {
            switch(offset)
            {
            case 0x00:
                // NBW (11:8): words in the input FIFO; DINNE (12). The model
                // consumes words at once, so the FIFO reads empty.
                return cr & ~(0x1F00u);
            case 0x08: return str & 0x1F;
            case 0x20: return imr;
            case 0x24: return 1u | (dcis ? 2u : 0u); // DINIS: FIFO ready; DCIS
            }
            if(offset >= 0x0C && offset <= 0x1C) return digest[(offset - 0x0C) / 4];
            if(offset >= 0x310 && offset <= 0x32C) return digest[(offset - 0x310) / 4];
            if(offset >= 0xF8 && offset < 0x1D0)
            {
                LogOnce("csr", "SEDS_NOT_MODELLED HASH: context swap registers (37.4.8)");
                return 0;
            }
            return 0;
        }

        public void WriteDoubleWord(long offset, uint value)
        {
            switch(offset)
            {
            case 0x00:
                cr = (cr & ~0x000500F8u) | (value & 0x000500F8u);
                if((value & (1u << 6)) != 0) LogOnce("hmac", "SEDS_NOT_MODELLED HASH: HMAC mode (37.4.7)");
                if((value & (1u << 3)) != 0) LogOnce("dma", "SEDS_NOT_MODELLED HASH: DMA (37.4.5)");
                if((value & (1u << 2)) != 0)
                {
                    // INIT: start a new digest with the selected algorithm.
                    data.Clear();
                    dcis = false;
                }
                break;
            case 0x04:
                AppendWord(value);
                break;
            case 0x08:
                str = value & 0x1F;
                if((value & (1u << 8)) != 0) Finish();
                break;
            case 0x20:
                imr = value & 3;
                if(imr != 0) LogOnce("irq", "SEDS_NOT_MODELLED HASH: interrupts");
                break;
            default:
                break;
            }
        }

        private void AppendWord(uint value)
        {
            // 37.4.3 data swapping: DATATYPE 00 none (word is big-endian
            // message data), 01 half-word, 10 byte (memory byte order), 11 bit.
            var w = value;
            switch((cr >> 4) & 3)
            {
            case 0: w = Swap(value); break;
            case 1: w = Swap((value >> 16) | (value << 16)); break;
            case 2: break;
            case 3: w = Swap(BitReverse(value)); LogOnce("bit", "HASH: bit-string data type used"); break;
            }
            // w now holds the four message bytes in little-endian order.
            data.Add((byte)w); data.Add((byte)(w >> 8)); data.Add((byte)(w >> 16)); data.Add((byte)(w >> 24));
            lastWordValid = true;
        }

        private void Finish()
        {
            // NBLW: valid bits of the last word written; 0 means all 32.
            var nblw = (int)(str & 0x1F);
            if(lastWordValid && nblw != 0)
            {
                var drop = 4 - (nblw + 7) / 8;
                data.RemoveRange(data.Count - drop, drop);
                if(nblw % 8 != 0) LogOnce("nblw", "SEDS_NOT_MODELLED HASH: NBLW not a multiple of 8");
            }
            var algo = ((cr >> 17) & 2) | ((cr >> 7) & 1);
            byte[] hash;
            var input = data.ToArray();
            switch(algo)
            {
            case 0: using(var h = SHA1.Create()) hash = h.ComputeHash(input); break;
            case 1: using(var h = MD5.Create()) hash = h.ComputeHash(input); break;
            case 2: hash = Sha224(input); break;
            default: using(var h = SHA256.Create()) hash = h.ComputeHash(input); break;
            }
            digest = new uint[8];
            for(var i = 0; i < hash.Length / 4 && i < 8; i++)
                digest[i] = (uint)(hash[4 * i] << 24 | hash[4 * i + 1] << 16 | hash[4 * i + 2] << 8 | hash[4 * i + 3]);
            if(algo == 1)
            {
                // MD5 output is little-endian words (37.4.6).
                for(var i = 0; i < 4; i++) digest[i] = Swap(digest[i]);
            }
            digests++;
            dcis = true;
            data.Clear();
            lastWordValid = false;
        }

        private static byte[] Sha224(byte[] input)
        {
            // SHA-224 = SHA-256 with other initial values, truncated (FIPS 180-4);
            // .NET has no SHA-224, so it is computed here.
            uint[] h = { 0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7, 0xbefa4fa4 };
            var full = Sha256Core(input, h);
            var outp = new byte[28];
            Array.Copy(full, outp, 28);
            return outp;
        }

        private static readonly uint[] K = {
            0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
            0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
            0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
            0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2 };

        private static byte[] Sha256Core(byte[] msg, uint[] init)
        {
            var h = (uint[])init.Clone();
            var len = msg.Length;
            var padded = new byte[((len + 9 + 63) / 64) * 64];
            Array.Copy(msg, padded, len);
            padded[len] = 0x80;
            var bits = (ulong)len * 8;
            for(var i = 0; i < 8; i++) padded[padded.Length - 1 - i] = (byte)(bits >> (8 * i));
            var w = new uint[64];
            for(var off = 0; off < padded.Length; off += 64)
            {
                for(var i = 0; i < 16; i++) w[i] = (uint)(padded[off + 4 * i] << 24 | padded[off + 4 * i + 1] << 16 | padded[off + 4 * i + 2] << 8 | padded[off + 4 * i + 3]);
                for(var i = 16; i < 64; i++)
                {
                    var s0 = Ror(w[i - 15], 7) ^ Ror(w[i - 15], 18) ^ (w[i - 15] >> 3);
                    var s1 = Ror(w[i - 2], 17) ^ Ror(w[i - 2], 19) ^ (w[i - 2] >> 10);
                    w[i] = w[i - 16] + s0 + w[i - 7] + s1;
                }
                uint a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
                for(var i = 0; i < 64; i++)
                {
                    var t1 = hh + (Ror(e, 6) ^ Ror(e, 11) ^ Ror(e, 25)) + ((e & f) ^ (~e & g)) + K[i] + w[i];
                    var t2 = (Ror(a, 2) ^ Ror(a, 13) ^ Ror(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
                    hh = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
                }
                h[0] += a; h[1] += b; h[2] += c; h[3] += d; h[4] += e; h[5] += f; h[6] += g; h[7] += hh;
            }
            var outp = new byte[32];
            for(var i = 0; i < 8; i++) { outp[4 * i] = (byte)(h[i] >> 24); outp[4 * i + 1] = (byte)(h[i] >> 16); outp[4 * i + 2] = (byte)(h[i] >> 8); outp[4 * i + 3] = (byte)h[i]; }
            return outp;
        }

        private static uint Ror(uint x, int n) { return (x >> n) | (x << (32 - n)); }
        private static uint Swap(uint v) { return (v >> 24) | ((v >> 8) & 0xFF00) | ((v << 8) & 0xFF0000) | (v << 24); }
        private static uint BitReverse(uint v)
        {
            uint r = 0;
            for(var i = 0; i < 32; i++) { r = (r << 1) | (v & 1); v >>= 1; }
            return r;
        }

        private void LogOnce(string key, string message)
        {
            if(logged.Add(key)) this.Log(LogLevel.Warning, message);
        }

        public ulong GetDigests() { return digests; }

        private readonly IMachine machine;
        private readonly List<byte> data = new List<byte>();
        private readonly HashSet<string> logged = new HashSet<string>();
        private uint cr, str, imr;
        private bool dcis, lastWordValid;
        private uint[] digest;
        private ulong digests;
    }
}
