"""native/build_board.py finds the firmware link edge in both CMake layouts."""
import importlib.util
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('build_board', ROOT / 'native' / 'build_board.py')
BUILD_BOARD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BUILD_BOARD)


def ninja(edge: str) -> str:
    return (edge + ' CMakeFiles/app.dir/main.c.obj CMakeFiles/app.dir/b.c.obj | link.ld\n'
            '  LINK_FLAGS = -T link.ld\n'
            'build Board' + 'Bootloader.elf: C_EXECUTABLE_LINKER__boot_Release CMakeFiles/boot.dir/x.c.obj\n'
            'build sdk.a: CUSTOM_COMMAND\n  COMMAND = cd sdk && python3 build.py build --crate-type staticlib --release\n')


class LinkEdgeTests(unittest.TestCase):
    def run_layout(self, edge):
        with tempfile.TemporaryDirectory() as d:
            (Path(d) / 'build.ninja').write_text(ninja(edge))
            elf, objs, _ = BUILD_BOARD.ninja_link(Path(d))
        self.assertEqual(elf, 'Board.elf')
        self.assertEqual(objs, ['CMakeFiles/app.dir/main.c.obj', 'CMakeFiles/app.dir/b.c.obj'])

    def test_single_output_edge(self):
        self.run_layout('build Board.elf: C_EXECUTABLE_LINKER__app_Release')

    def test_launchcore3_edge_with_byproducts(self):
        # LaunchCore 3 declares the image byproducts on the link edge.
        self.run_layout('build Board.elf Board.bin Board.launchcore.img | ${cmake_ninja_workdir}Board.bin '
                        '${cmake_ninja_workdir}Board.launchcore.img: C_EXECUTABLE_LINKER__app_Release')


if __name__ == '__main__':
    unittest.main()
