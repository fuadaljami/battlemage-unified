// The pixel stage given to a depth-only mesh pipeline on Intel Arc Alchemist
// (`host::depth_only_pixel_stage`): it reads nothing and writes nothing.
// Built with: dxc -T ps_6_5 -E main -Fo empty_ps.dxil empty_ps.hlsl
void main() {}
