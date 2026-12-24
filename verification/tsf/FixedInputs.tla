---------------------------- MODULE FixedInputs ----------------------------
EXTENDS TsfIpc, RustRuns

\* 固定按键类型序列，不限制宿主与协议的全部调度交错。
InputInit == HostInit /\ kind = Inputs
FixedSpec == InputInit /\ [][HostNext]_all
=============================================================================
