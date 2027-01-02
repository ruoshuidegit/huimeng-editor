import test from "node:test";
import assert from "node:assert/strict";
import {ReviewPlayback} from "../src/reviewPlayback.ts";

const video = (...ranges) => ({length:ranges.length,start:i=>ranges[i][0],end:i=>ranges[i][1]});
test("播放记录剔除跳转、静音和暂停，并与原生已播放区间取交集",()=>{
  const p=new ReviewPlayback();
  p.sample(0,0,true);
  p.sample(900,900,true);
  p.sample(8000,1000,true);
  p.sample(8400,1400,true);
  p.sample(8800,1800,false);
  p.sample(9200,2200,true);
  p.stop();
  p.sample(9900,4300,true);
  assert.deepEqual(p.spans(video([0.1,0.85],[8,8.5]),12000),[[100,850],[8000,8400]]);
  assert.deepEqual(p.spans(video(),12000),[]);
});
test("同一片段重复播放不增加覆盖，不跨版本复用",()=>{
  const p=new ReviewPlayback();
  for(let i=0;i<3;i++){
    p.sample(0,i*5000,true);
    p.sample(3000,i*5000+3000,true);
    p.stop();
  }
  assert.deepEqual(p.spans(video([0,4]),12000),[[0,3000]]);
  assert.deepEqual(new ReviewPlayback().spans(video([0,4]),12000),[]);
});
test("隐藏、缓冲或无效时钟中断后不补计空档",()=>{
  const p=new ReviewPlayback();
  p.sample(0,0,true);
  p.sample(792,792,true);
  p.stop();
  p.sample(4200,4200,true);
  p.sample(NaN,4500,true);
  p.sample(6000,6000,true);
  p.sample(8000,Infinity,true);
  p.sample(8500,8500,true);
  p.sample(8750,8750,true);
  assert.deepEqual(p.spans(video([0,12]),12000),[[0,792],[8500,8750]]);
  assert.deepEqual(p.spans(video([0,12]),NaN),[]);
  assert.deepEqual(p.spans(video([NaN,10]),12000),[]);
});
