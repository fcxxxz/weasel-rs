---------------------------- MODULE TsfGeometry ----------------------------
EXTENDS Integers, Sequences

\* 纯运算。空序列表示隐藏，retain 表示沿用已验证的位置。
HiddenView == <<0,0,0,0>>
Retain == <<"retain">>
Position(rect, verified) == [anchor |-> rect, cache |-> verified]

\* GetTextExt 成功后按文字起点检查视图。裁剪标志只用于缺陷注入。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextview-gettextext
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextview-getscreenext
Place(box, area, clipped, previous, bugs) ==
  LET x == box[1]
      y == box[2]
      inside == area[1] <= x /\ x < area[3] /\ area[2] <= y /\ y < area[4]
      invalid == box[3] < x \/ box[4] < y
      missing == area[1] >= area[3] \/ area[2] >= area[4]
      skip == ("PointOnly" \in bugs /\ x # box[3]) \/ ("RejectClipped" \in bugs /\ clipped)
  IN IF invalid THEN Position(<<>>, "CacheHidden" \in bugs /\ inside /\ box[4] = y)
     ELSE IF box[4] > y THEN Position(box, FALSE)
     ELSE IF missing \/ skip THEN Position(<<>>, FALSE)
     ELSE IF inside THEN Position(<<x,y,box[3],y+1>>, TRUE)
     ELSE IF previous /\ box # HiddenView THEN Position(Retain, TRUE)
     ELSE Position(<<area[1],area[2],area[1],area[2]+1>>, "CacheCorner" \in bugs)

\* 正高度矩形转换后至少保留一个物理像素。任一角点失败时整体回退。
DpiBounds(raw, scaled, result, bugs) ==
  IF result = "both" THEN
    IF raw[4] > raw[2] /\ scaled[4] = scaled[2]
    THEN [scaled EXCEPT ![4] = @ + 1] ELSE scaled
  ELSE IF result = "first" /\ "HalfScaled" \in bugs
       THEN <<scaled[1], scaled[2], raw[3], raw[4]>> ELSE raw
=============================================================================
