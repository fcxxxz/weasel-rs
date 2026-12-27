---------------------------- MODULE MCGeometry ----------------------------
EXTENDS TsfGeometry
CONSTANT Bugs

\* GetTextExt 成功、无 HWND。宿主输入独立于 TIP 能否定位。
\* 裁剪不限制宽高。两次查询之间视图可以移动或隐藏。
\* 非负宽高是兼容性模型的输入范围，TSF 文档未逐项保证这些组合。
Views(coords) ==
  {<<l,t,r,b>> \in coords \X coords \X coords \X coords : l < r /\ t < b}
  \cup {HiddenView}
Samples(xs, ys, widths, heights, areas) ==
  xs \X ys \X widths \X heights \X BOOLEAN \X areas \X BOOLEAN

\* 小范围完整枚举，另取真实屏幕边界与负坐标供 Windows 逐项比对。
Small == Samples(-2..2, -2..2, 0..3, 0..3, Views(-1..1))
\* 防御性样本包含反向文本、零面积及反向视图，不假定它们符合 TSF 约定。
Boundary == Samples({0,5,10}, {0,5,10}, -1..1, -1..1,
                    {<<0,0,10,10>>, <<5,0,5,10>>, <<0,5,10,5>>, <<10,0,5,10>>, <<0,10,10,5>>})
Desktop == Boundary \cup Samples({-81,-80,-79,-1,0,1,79,80,2559,2560},
                   {-1,0,1,9,10,11,49,50,1527,1599,1600},
                   {0,1,2,13,2560}, {0,1,52},
                   {HiddenView, <<0,0,2560,1600>>, <<-80,10,80,50>>})

VARIABLE sample
SmallSpec == sample \in Small /\ [][UNCHANGED sample]_sample
DesktopSpec == sample \in Desktop /\ [][UNCHANGED sample]_sample

\* 前一步普通插入符或已验证的零高锚点。第三步固定越界，检查是否仍可保留。
Box == <<sample[1], sample[2], sample[1]+sample[3], sample[2]+sample[4]>>
Area == sample[6]
Previous == sample[7]
Before == Place(<<5,5,5,IF Previous THEN 5 ELSE 25>>, <<0,0,10,30>>, FALSE, FALSE, {}).anchor
Result == Place(Box, Area, sample[5], Previous, Bugs)
After == Result.anchor
Follow == Place(<<10,10,11,10>>, <<0,0,10,10>>, FALSE, Result.cache, {}).anchor

\* 从输入独立描述预期结果，避免用 Place 自身定义正确性。
Inside == Box[1] >= Area[1] /\ Box[1] < Area[3] /\ Box[2] >= Area[2] /\ Box[2] < Area[4]
ValidText == sample[3] >= 0 /\ sample[4] >= 0
VisibleView == Area[1] < Area[3] /\ Area[2] < Area[4]
VisibleFallback == ValidText /\ sample[4] = 0 /\ VisibleView => After # <<>>
Placement ==
  IF ~ValidText THEN After = <<>>
  ELSE IF sample[4] > 0 THEN After = Box
  ELSE IF ~VisibleView THEN After = <<>>
  ELSE IF Inside THEN After = <<Box[1], Box[2], Box[3], Box[2]+1>>
  ELSE IF Previous /\ Box # HiddenView THEN After = <<"retain">>
  ELSE After = <<Area[1], Area[2], Area[1], Area[2]+1>>
RetainVerified ==
  (Follow = <<"retain">>) =
    (ValidText /\ sample[4] = 0 /\ VisibleView /\ (Inside \/ (Previous /\ Box # HiddenView)))

\* 星露谷 WinDbg 观测。仅记录已通过前置检查的一次 MSCTF 内部路径，
\* 不把内部 cfCandForm[0].dwIndex 当成公开 API 的合法索引。
Stardew == [langid |-> 2052, candIndex |-> "0xFFFFFFFF", compStyle |-> 0,
            rect |-> <<2559,1527,2560,1527>>, clipped |-> FALSE]
MatchesCapture ==
  /\ Stardew.langid % 1024 = 4  \* PRIMARYLANGID(0x0804) = LANG_CHINESE
  /\ Stardew.candIndex = "0xFFFFFFFF" /\ Stardew.compStyle = 0  \* CFS_DEFAULT
  /\ Box = Stardew.rect /\ sample[5] = Stardew.clipped
\* 2560×1600 是测试视图假设，未观测到游戏的 GetScreenExt 返回值。
NeverStardew == ~(MatchesCapture /\ Area = <<0,0,2560,1600>> /\ ~Previous
                 /\ After = <<2559,1527,2560,1528>>)
=============================================================================
