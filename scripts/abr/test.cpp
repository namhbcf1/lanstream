#include "live_rate.h"
#include <cassert>
#include <iostream>
int main(){
  stream::LiveRate rates[3];
  for(auto& r:rates) r.start(36000,28108);
  for(int t=1;t<=120;t++){
    rates[0].tick(3,1,0);
    rates[1].tick(t<=7?70:4,t<=7?20:1,0);
    rates[2].tick(3,1,t==5?1:0);
    if(t==1) assert(rates[1].budget==25920 && rates[0].budget==36000);
    if(t==5) assert(rates[0].budget==38000 && rates[1].budget==18000 && rates[2].budget==30960);
    for(auto& r:rates){
      assert(r.budget>=18000 && r.budget<=60000);
      int fec=r.parity.load();
      assert(fec>=12 && fec<=30);
      assert(r.target.load()==std::clamp(r.budget*96/(100+fec)-692,10000,48000));
      if(t==5) assert(rates[2].parity.load()==23 && rates[0].parity.load()==20);
      if(t==120) assert(fec==12);
      if(t==120) assert(r.budget==60000);
    }
    if(t==1 || t%5==0) std::cout<<t<<"s "<<rates[0].budget<<' '<<rates[1].budget<<' '<<rates[2].budget<<'\n';
  }
}

